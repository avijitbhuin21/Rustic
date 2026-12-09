import React, { Suspense, useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { writeTextFileScoped } from '@/lib/fs-io';
import { toast } from 'sonner';
import { loader } from '@monaco-editor/react';
import { Skeleton } from '@/components/ui/skeleton';
import { useEditor } from '@/state/editor';
import { useSettings } from '@/state/settings';
import { formatWithPrettier, isPrettierLanguage } from '@/lib/prettier-client';
import { useFileChangeEffect } from '@/lib/use-file-change';
import { resolveSaveConflict } from './save-conflict-dialog';
import { getUnsavedBuffer, setUnsavedBuffer, dropUnsavedBuffer } from '@/lib/unsaved-buffers';
import { tabEntry, entryForModel, hasLiveModel, isTabOpen } from './tab-models';
import { UnsupportedFileView } from './unsupported-file-view';
import { InlineChat } from './inline-chat';
import { watchMonacoTheme } from '@/lib/monaco-theme';
import {
  setActiveEditor,
  clearActiveEditor,
  formatActiveEditor,
  setActiveSaver,
  clearActiveSaver,
  setActiveInlineChat,
  clearActiveInlineChat,
  applyFormattedContent,
  isFormatterUnavailable,
} from '@/lib/active-editor';

import EditorWorker from 'monaco-editor/esm/vs/editor/editor.worker?worker';
import JsonWorker from 'monaco-editor/esm/vs/language/json/json.worker?worker';
import CssWorker from 'monaco-editor/esm/vs/language/css/css.worker?worker';
import HtmlWorker from 'monaco-editor/esm/vs/language/html/html.worker?worker';
import TsWorker from 'monaco-editor/esm/vs/language/typescript/ts.worker?worker';

if (typeof self !== 'undefined' && !self.MonacoEnvironment) {
  self.MonacoEnvironment = {
    getWorker(_workerId, label) {
      switch (label) {
        case 'json':
          return new JsonWorker();
        case 'css':
        case 'scss':
        case 'less':
          return new CssWorker();
        case 'html':
        case 'handlebars':
        case 'razor':
          return new HtmlWorker();
        case 'typescript':
        case 'javascript':
          return new TsWorker();
        default:
          return new EditorWorker();
      }
    },
  };
}

// Pre-fetch the @monaco-editor/react bundle the moment this module loads.
// Previously it only started loading after file content arrived (because the
// component returned <Fallback /> while content === null, so MonacoReact never
// rendered until content was ready — sequential instead of parallel).
const _monacoReactImport = import('@monaco-editor/react');
const MonacoReact = React.lazy(() =>
  _monacoReactImport.then((m) => ({ default: m.default }))
);

function registerPipRequirementsLanguage(monaco) {
  if (monaco.languages.getLanguages().some((l) => l.id === 'pip-requirements')) return;
  monaco.languages.register({ id: 'pip-requirements' });
  monaco.languages.setLanguageConfiguration('pip-requirements', {
    comments: { lineComment: '#' },
  });
  // Stateless tokenizer — rules are tried top-to-bottom; order matters.
  // Package names start with a letter; version numbers start with a digit.
  // This prevents the ambiguity that caused a stateful tokenizer to mis-color
  // version strings (e.g. "1.0.0") as package-name tokens.
  monaco.languages.setMonarchTokensProvider('pip-requirements', {
    defaultToken: '',
    tokenizer: {
      root: [
        // Full-line comments
        [/#.*$/, 'comment'],
        // CLI flags: -r, -e, --index-url, --extra-index-url, etc.
        [/--?[a-zA-Z][\w-]*/, 'keyword'],
        // Extras block: [standard], [binary,pool]
        [/\[[^\]]*\]/, 'string'],
        // Environment markers after semicolon
        [/;.*$/, 'comment'],
        // Version operators (longest match first)
        [/===|~=|!=|>=|<=|==|[><]/, 'keyword'],
        // Version numbers — MUST start with a digit so "boto3" is not split here
        [/\d[0-9a-zA-Z.*+!]*/, 'number'],
        // Package names — start with letter, may contain hyphens/underscores/dots
        [/[a-zA-Z][a-zA-Z0-9._-]*/, 'variable'],
        // Commas between version constraints
        [/,/, 'delimiter'],
      ],
    },
  });
}

let monacoConfigured = false;
function configureMonaco() {
  if (monacoConfigured) return;
  monacoConfigured = true;
  import('monaco-editor').then((monaco) => {
    loader.config({ monaco });
    return loader.init();
  }).then((monaco) => {
    if (monaco.languages.typescript) {
      monaco.languages.typescript.typescriptDefaults.setDiagnosticsOptions({
        noSemanticValidation: false,
        noSyntaxValidation: false,
      });
      monaco.languages.typescript.javascriptDefaults.setDiagnosticsOptions({
        noSemanticValidation: false,
        noSyntaxValidation: false,
      });
    }
    registerPipRequirementsLanguage(monaco);
    // `rustic-dark` follows the app theme (find-widget highlights use the
    // theme accent so they stay distinct from global-search decorations).
    watchMonacoTheme(monaco);
    // Route Monaco's link-click (Ctrl/Cmd+click on URLs in code, comments,
    // strings) through Tauri's shell.open so it lands in the user's default
    // browser instead of navigating the WebView itself. Without this, Monaco's
    // built-in opener calls window.open / window.location and the editor
    // panel gets replaced by the link target.
    if (typeof monaco.editor.registerLinkOpener === 'function') {
      monaco.editor.registerLinkOpener({
        async open(resource) {
          try {
            const href =
              typeof resource?.toString === 'function'
                ? resource.toString(true)
                : String(resource);
            if (!/^(https?|mailto):/i.test(href)) return false;
            const { open } = await import('@tauri-apps/plugin-shell');
            await open(href);
            return true;
          } catch {
            return false;
          }
        },
      });
    }
  }).catch(() => {});
}

// Kick off Monaco worker initialisation immediately when this module is first
// imported — not deferred to a useEffect inside the component.
configureMonaco();

// Victor Mono is the IDE's bundled default code font (see globals.css). The
// system-mono tail are only fallbacks for the brief pre-load window.
const DEFAULT_EDITOR_FONT = "'Victor Mono', ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace";

// Build a Monaco editor-options object from our settings shape. These are the
// fields that `editor.updateOptions` accepts at runtime. Keep this in sync
// with the fields rendered by editor-settings.jsx.
function buildEditorOptions(e = {}) {
  return {
    fontSize: 13,
    fontFamily: e.font_family || DEFAULT_EDITOR_FONT,
    // Monaco renders OpenType ligatures natively (Victor Mono has a rich set:
    // ->, =>, !=, ===, >=, etc.). Opt-out via the `font_ligatures: false`
    // setting for users who dislike them.
    fontLigatures: e.font_ligatures === false ? false : true,
    minimap: { enabled: !!e.minimap },
    scrollBeyondLastLine: false,
    automaticLayout: true,
    bracketPairColorization: { enabled: e.bracket_pair_colorization !== false },
    stickyScroll: { enabled: e.sticky_scroll !== false },
    smoothScrolling: e.smooth_scrolling !== false,
    cursorBlinking: e.cursor_blink === false ? 'solid' : 'smooth',
    cursorStyle: e.cursor_style || 'line',
    cursorSmoothCaretAnimation: e.cursor_smooth_caret || 'off',
    renderLineHighlight: 'all',
    guides: { indentation: e.indent_guides !== false },
    autoIndent: e.auto_indent || 'advanced',
    wordWrap: e.word_wrap ? 'on' : 'off',
    lineNumbers: e.line_numbers === false ? 'off' : 'on',
    renderWhitespace: e.render_whitespace || 'none',
    // Includes constructor-only counterparts so the first mount honours them
    // even though updateOptions later ignores these — they get routed to the
    // model by Monaco during construction. We separately push them to the
    // model via applyModelOptions below for runtime changes.
    tabSize: e.tab_size ?? 4,
    insertSpaces: e.insert_spaces !== false,
    unicodeHighlight: {
      invisibleCharacters: !!e.show_zero_width_characters,
      ambiguousCharacters: !!e.show_zero_width_characters,
    },
    largeFileOptimizations: true,
  };
}

// `tabSize` and `insertSpaces` are model-level options — `editor.updateOptions`
// silently ignores them, so we have to push them to the model directly when
// settings change.
function applyModelOptions(editor, e = {}) {
  const model = editor.getModel?.();
  if (!model) return;
  model.updateOptions({
    tabSize: e.tab_size ?? 4,
    insertSpaces: e.insert_spaces !== false,
  });
}

const DEFAULT_EDITOR_OPTIONS = buildEditorOptions();

/** Replace a model's text as one undoable edit, via the editor when it shows that model. */
function writeToModel(editor, model, text) {
  if (!model || model.isDisposed()) return;
  if (editor && editor.getModel() === model) {
    applyFormattedContent(editor, text);
    return;
  }
  model.pushStackElement();
  model.pushEditOperations([], [{ range: model.getFullModelRange(), text, forceMoveMarkers: true }], () => null);
  model.pushStackElement();
}

function Fallback() {
  return (
    <div className="flex h-full w-full flex-col gap-2 p-4">
      <Skeleton className="h-4 w-1/3" />
      <Skeleton className="h-4 w-2/3" />
      <Skeleton className="h-4 w-1/2" />
      <Skeleton className="h-4 w-3/4" />
      <Skeleton className="h-4 w-1/4" />
    </div>
  );
}

export default function MonacoEditor({ tab }) {
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(null);
  const editorRef = useRef(null);
  const monacoRef = useRef(null);
  const loadSeqRef = useRef(0);
  // Active search-result decoration — cleared before placing a new one so
  // navigating between matches in the same file doesn't stack decorations.
  const searchDecoRef = useRef(null);
  const tabRef = useRef(tab);
  tabRef.current = tab;

  const editorSettings = useSettings((s) => s.settings?.editor);

  // Stable saver reference — set inside the save() useCallback below. Keeps a
  // fixed function identity for setActiveSaver so we don't have to re-register
  // every time the save closure changes.
  const saveRef = useRef(async () => {});
  const stableSaver = useCallback(() => saveRef.current(), []);

  // Inline chat (Ctrl+I): one session per editor, anchored at the selection
  // (or cursor) it was opened on. Pressing the key again refocuses its prompt.
  const [inlineChat, setInlineChat] = useState(null);
  const inlineChatRef = useRef(null);
  inlineChatRef.current = inlineChat;
  const inlineChatSeq = useRef(0);
  const openInlineChat = useCallback(() => {
    const editor = editorRef.current;
    const monaco = monacoRef.current;
    if (!editor || !monaco || !editor.getModel()) return;
    if (editor.getOption(monaco.editor.EditorOption.readOnly)) return;
    if (inlineChatRef.current) {
      editor.getDomNode()?.querySelector('[data-inline-chat] textarea')?.focus();
      return;
    }
    const sel = editor.getSelection();
    if (!sel) return;
    inlineChatSeq.current += 1;
    setInlineChat({
      id: inlineChatSeq.current,
      range: {
        startLineNumber: sel.startLineNumber,
        startColumn: sel.startColumn,
        endLineNumber: sel.endLineNumber,
        endColumn: sel.endColumn,
      },
    });
  }, []);
  const closeInlineChat = useCallback(() => setInlineChat(null), []);

  const setDirty = useEditor((s) => s.setDirty);
  const setCursor = useEditor((s) => s.setCursor);
  const saveCursorForTab = useEditor((s) => s.saveCursorForTab);
  // Subscribe so we can react when pendingNav changes while this tab is already
  // the active (rendered) tab — no activation runs then,
  // so the useEffect below handles the navigation imperatively.
  const pendingNav = useEditor((s) => s.pendingNav);

  // Place a yellow inline decoration on the matched range and scroll to it.
  // Clears any previous search decoration first so navigating between results
  // in the same file never stacks highlights.
  const applySearchHighlight = useCallback((editor, range) => {
    if (searchDecoRef.current) {
      searchDecoRef.current.clear();
      searchDecoRef.current = null;
    }
    searchDecoRef.current = editor.createDecorationsCollection([{
      range,
      options: { inlineClassName: 'search-match-highlight' },
    }]);
    editor.revealRangeInCenter(range);
    editor.setPosition({ lineNumber: range.startLineNumber, column: range.startColumn });
    const pos = editor.getPosition();
    if (pos) setCursor(pos.lineNumber, pos.column);
  }, [setCursor]);

  // Build a Monaco range from pendingNav fields (0-indexed offsets → 1-indexed columns).
  const navToRange = (nav) => ({
    startLineNumber: nav.line,
    startColumn:     (nav.matchStart ?? 0) + 1,
    endLineNumber:   nav.line,
    endColumn:       (nav.matchEnd   ?? nav.matchStart ?? 0) + 1,
  });

  // Show a tab's model in the editor, restoring its view state (or its stored
  // cursor on first open) and any pending search navigation.
  const attachTab = useCallback((editor, entry, t, fresh) => {
    const prev = editor.getModel();
    if (prev !== entry.model) {
      const prevEntry = entryForModel(prev);
      if (prevEntry) prevEntry.viewState = editor.saveViewState();
      editor.setModel(entry.model);
      if (prev && !prev.isDisposed() && !entryForModel(prev)) prev.dispose();
    }
    setLoading(false);
    setActiveEditor(editor, t);

    const { pendingNav, clearPendingNav } = useEditor.getState();
    if (pendingNav?.tabId === t.id && pendingNav.line >= 1) {
      clearPendingNav();
      try { applySearchHighlight(editor, navToRange(pendingNav)); } catch {}
      return;
    }

    if (!fresh && entry.viewState) {
      try { editor.restoreViewState(entry.viewState); } catch {}
    } else {
      const stored = t.lastCursor;
      if (stored?.line >= 1) {
        try {
          editor.setPosition({ lineNumber: stored.line, column: stored.column });
          editor.revealPositionInCenter({ lineNumber: stored.line, column: stored.column });
        } catch {}
      }
    }
    const pos = editor.getPosition();
    if (pos) setCursor(pos.lineNumber, pos.column);
  }, [setCursor, applySearchHighlight]);

  // Re-read a clean tab's file and swap the text in place (undo-preserving)
  // when it changed on disk, e.g. while the tab was in the background.
  const reloadIfClean = useCallback(async (t) => {
    if (t.scratch || !t.path) return;
    const entry = tabEntry(t.id);
    const model = entry.model;
    if (!model || model.isDisposed() || model.getValue() !== entry.original) return;
    try {
      const text = (await invoke('read_file_content', { path: t.path })) ?? '';
      if (model.isDisposed() || text === entry.original || model.getValue() !== entry.original) return;
      entry.original = text;
      writeToModel(editorRef.current, model, text);
      dropUnsavedBuffer(t.id);
      setDirty(t.id, false);
    } catch {
      // File unreadable mid-change (delete/rename in flight) — keep the
      // buffer as-is; the explorer/tab close flow handles removal.
    }
  }, [setDirty]);

  // Bring the current tab into the editor: reuse its live model, or load the
  // file (or its unsaved buffer) into a new one.
  const activateRef = useRef(null);
  activateRef.current = (editor, monaco) => {
    const t = tabRef.current;
    const seq = ++loadSeqRef.current;
    setError(null);
    setInlineChat(null);
    searchDecoRef.current?.clear();
    searchDecoRef.current = null;
    const entry = tabEntry(t.id);
    if (hasLiveModel(t.id)) {
      attachTab(editor, entry, t, false);
      reloadIfClean(t);
      return;
    }
    setLoading(true);
    const load = t.scratch || !t.path
      ? Promise.resolve('')
      : invoke('read_file_content', { path: t.path });
    load
      .then((text) => {
        if (seq !== loadSeqRef.current || editor !== editorRef.current) return;
        if (!hasLiveModel(t.id)) {
          if (!isTabOpen(t.id)) return;
          const disk = text ?? '';
          const cached = getUnsavedBuffer(t.id);
          entry.original = cached ? cached.original : disk;
          entry.viewState = null;
          entry.model = monaco.editor.createModel(cached ? cached.value : disk, t.language || 'plaintext');
          const settings = useSettings.getState().settings?.editor ?? {};
          entry.model.updateOptions({
            tabSize: settings.tab_size ?? 4,
            insertSpaces: settings.insert_spaces !== false,
          });
          if (cached) setDirty(t.id, true);
          attachTab(editor, entry, t, true);
        } else {
          attachTab(editor, entry, t, false);
        }
      })
      .catch((err) => {
        if (seq !== loadSeqRef.current) return;
        setError(String(err));
        setLoading(false);
      });
  };

  // Handle the case where the target file is already the active tab: no
  // activation runs then, so navigate here.
  useEffect(() => {
    if (!pendingNav || pendingNav.tabId !== tab.id) return;
    if (loading) return; // activation handles it once content finishes loading
    const editor = editorRef.current;
    if (!editor) return;
    useEditor.getState().clearPendingNav();
    try { applySearchHighlight(editor, navToRange(pendingNav)); } catch {}
  }, [pendingNav, tab.id, loading, applySearchHighlight]);

  useEffect(() => {
    const editor = editorRef.current;
    const monaco = monacoRef.current;
    if (editor && monaco) activateRef.current(editor, monaco);
    else setError(null);
  }, [tab.id, tab.path, tab.scratch]);

  useEffect(() => () => { loadSeqRef.current += 1; }, []);

  const handleMount = useCallback((editor, monaco) => {
    editorRef.current = editor;
    monacoRef.current = monaco;

    // Apply the persisted editor settings immediately on mount. The reactive
    // useEffect below doesn't re-fire when a new Monaco instance mounts with the
    // same settings reference it already had (deps haven't changed). Without
    // this, freshly-opened tabs render with module defaults until the user
    // edits a setting while an editor is alive.
    const initial = useSettings.getState().settings?.editor;
    if (initial) {
      editor.updateOptions(buildEditorOptions(initial));
      applyModelOptions(editor, initial);
    }

    activateRef.current(editor, monaco);

    editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS, async () => {
      await saveRef.current();
    });
    editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyF, () => {
      editor.getAction('actions.find')?.run();
    });
    editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyH, () => {
      editor.getAction('editor.action.startFindReplaceAction')?.run();
    });
    // Alt+Shift+F: format the document via our resolver (custom formatter →
    // Prettier → Monaco fallback). The global keybinding-bridge dispatches
    // the same command for editor-internal contexts, but registering it on
    // Monaco directly means it still works if a user disables the bridge.
    editor.addCommand(
      monaco.KeyMod.Alt | monaco.KeyMod.Shift | monaco.KeyCode.KeyF,
      () => { formatActiveEditor(); }
    );

    // Register as the focused editor so global shortcuts (format etc.) can
    // act on the right buffer.
    setActiveEditor(editor, tabRef.current);
    setActiveSaver(stableSaver);
    setActiveInlineChat(openInlineChat);
    editor.onDidFocusEditorWidget(() => {
      setActiveEditor(editor, tabRef.current);
      setActiveSaver(stableSaver);
      setActiveInlineChat(openInlineChat);
    });

    const rememberView = () => {
      const entry = entryForModel(editor.getModel());
      if (entry) entry.viewState = editor.saveViewState();
    };
    editor.onDidChangeCursorPosition((e) => {
      const id = tabRef.current.id;
      if (editor.getModel() !== tabEntry(id).model) return;
      setCursor(e.position.lineNumber, e.position.column);
      saveCursorForTab(id, e.position.lineNumber, e.position.column);
      rememberView();
    });
    editor.onDidScrollChange(rememberView);

    editor.onDidDispose(() => {
      if (editorRef.current === editor) editorRef.current = null;
      clearActiveEditor(editor);
      clearActiveSaver(stableSaver);
      clearActiveInlineChat(openInlineChat);
    });
  }, [setCursor, saveCursorForTab, openInlineChat, stableSaver]);

  // Reactively push every editor setting to Monaco when settings change.
  // We pass the full options each time — Monaco diffs internally and only
  // applies actual changes, so this is cheap.
  useEffect(() => {
    if (!editorRef.current || !editorSettings) return;
    editorRef.current.updateOptions(buildEditorOptions(editorSettings));
    applyModelOptions(editorRef.current, editorSettings);
  }, [editorSettings]);

  // Live reload: when the file changes on disk and the buffer is CLEAN,
  // swap the new content in place (applyFormattedContent preserves cursor
  // and undo stack). Dirty buffers keep the user's edits — the conflict is
  // resolved at save time via the save-conflict dialog below.
  useFileChangeEffect(
    tab.path,
    () => reloadIfClean(tabRef.current),
    { enabled: !tab.scratch && !!tab.path },
  );

  const save = useCallback(async () => {
    const editor = editorRef.current;
    const entry = tabEntry(tab.id);
    const model = entry.model;
    if (!editor || !tab.path || !model || model.isDisposed()) return;
    // Format-on-save: prefer an external formatter (rustfmt / ruff / shfmt /
    // prettier / etc.) configured in the Formatters modal. Falling back to
    // Monaco's built-in formatDocument covers JS/TS/JSON/CSS/HTML out of the
    // box for users who haven't set anything up.
    // Read format-on-save freshly from the store at save time rather than via
    // a render-driven ref — guards against any subscription staleness where
    // a toggle-off hasn't propagated to this closure's view of settings.
    const liveSettings = useSettings.getState().settings?.editor;
    const shown = () => editor.getModel() === model;
    if (liveSettings?.format_on_save !== false) {
      const lang = tab.language || 'plaintext';
      const source = model.getValue();
      let formatted = null;

      // Resolution order:
      //   1. Backend `formatter_format` — covers custom user formatters AND
      //      installed/detected built-ins (rustfmt, ruff, shfmt, gofmt, etc.).
      //      A custom formatter for a Prettier-handled language takes
      //      precedence over the bundle here.
      //   2. Bundled Prettier — runs in-worker for JS/TS/CSS/HTML/MD/YAML
      //      when nothing in (1) matched.
      //   3. Monaco's built-in formatDocument as the final fallback.
      try {
        const res = await invoke('formatter_format', {
          req: { language: lang, source, file_path: tab.path },
        });
        if (res?.formatted !== undefined) formatted = res.formatted;
      } catch (err) {
        // If no formatter is installed/configured on this machine, format-on-save
        // silently falls through to saving the file unformatted (and to the
        // Prettier/Monaco fallbacks below). Only surface genuine formatter errors.
        if (!isFormatterUnavailable(err)) {
          toast.error(`Formatter failed: ${err}`);
        }
      }

      if (formatted === null && isPrettierLanguage(lang)) {
        try {
          formatted = await formatWithPrettier(lang, source, {
            filepath: tab.path,
            tabWidth: editorSettings?.tab_size ?? 4,
            useTabs: !(editorSettings?.insert_spaces !== false),
          });
        } catch (err) {
          // Real syntax errors should be surfaced; silent "no parser" is
          // already filtered out by isPrettierLanguage gating.
          toast.error(`Prettier: ${err.message ?? err}`);
        }
      }

      if (formatted !== null && formatted !== source) {
        writeToModel(editor, model, formatted);
      } else if (formatted === null && shown()) {
        // No external formatter handled it — let Monaco's built-in providers
        // try (covers JSON/CSS/HTML/TS via the Monaco language workers, which
        // is useful as a fallback if Prettier loading fails for any reason).
        try { await editor.getAction('editor.action.formatDocument')?.run(); } catch {}
      }
    }
    if (model.isDisposed()) return;
    const value = model.getValue();
    try {
      // Stale-buffer guard: if the file changed on disk since this buffer
      // loaded (baseline = entry.original), don't silently overwrite the other
      // writer's content — open the conflict diff and let the user merge.
      let toWrite = value;
      let disk = null;
      try {
        disk = await invoke('read_file_content', { path: tab.path });
      } catch {
        disk = null; // deleted/unreadable on disk — plain save recreates it
      }
      if (disk !== null && disk !== entry.original && disk !== value) {
        const choice = await resolveSaveConflict({
          title: `${tab.title} changed on disk`,
          path: tab.path,
          language: tab.language || 'plaintext',
          diskContent: disk,
          bufferContent: value,
        });
        if (!choice) return; // cancelled — buffer stays dirty, nothing written
        if (choice.action === 'take-disk') {
          entry.original = disk;
          writeToModel(editor, model, disk);
          dropUnsavedBuffer(tab.id);
          setDirty(tab.id, false);
          return;
        }
        toWrite = choice.content ?? value;
        if (toWrite !== value) {
          entry.original = toWrite;
          writeToModel(editor, model, toWrite);
        }
      }
      await writeTextFileScoped(tab.path, toWrite);
      entry.original = toWrite;
      dropUnsavedBuffer(tab.id);
      setDirty(tab.id, model.isDisposed() ? false : model.getValue() !== toWrite);
      toast.success(`Saved ${tab.title}`);
      try {
        await invoke('buffer_external_change', { bufferId: 0, path: tab.path });
      } catch {}
    } catch (err) {
      toast.error(`Save failed: ${err}`);
    }
  }, [tab.id, tab.path, tab.title, tab.language, setDirty]);

  // Keep saveRef pointing at the latest save() closure so stableSaver always
  // calls into the up-to-date logic.
  saveRef.current = save;

  const handleChange = useCallback(
    (value) => {
      const entry = entryForModel(editorRef.current?.getModel());
      if (!entry) return;
      const v = value ?? '';
      setUnsavedBuffer(entry.tabId, v, entry.original);
      setDirty(entry.tabId, v !== entry.original);
    },
    [setDirty]
  );

  // Follow a language change on the same tab (the library's `language` prop
  // is pinned so it never retargets whichever model happens to be attached).
  useEffect(() => {
    const model = tabEntry(tab.id).model;
    if (model && !model.isDisposed() && monacoRef.current) {
      monacoRef.current.editor.setModelLanguage(model, tab.language || 'plaintext');
    }
  }, [tab.id, tab.language]);

  if (error) {
    if (/utf-?8|invalid (unicode|byte)|binary/i.test(error)) {
      return <UnsupportedFileView tab={tab} />;
    }
    return (
      <div className="flex h-full w-full items-center justify-center p-4 text-sm text-destructive">
        Failed to open: {error}
      </div>
    );
  }

  return (
    <Suspense fallback={<Fallback />}>
      <div className="relative h-full w-full">
        <MonacoReact
          height="100%"
          theme="rustic-dark"
          language="plaintext"
          defaultValue=""
          keepCurrentModel
          onChange={handleChange}
          onMount={handleMount}
          options={DEFAULT_EDITOR_OPTIONS}
          loading={<Fallback />}
        />
        {inlineChat && editorRef.current && monacoRef.current && (
          <InlineChat
            key={inlineChat.id}
            editor={editorRef.current}
            monaco={monacoRef.current}
            tab={tab}
            session={inlineChat}
            onClose={closeInlineChat}
          />
        )}
        {loading && (
          <div className="absolute inset-0 z-10 bg-background">
            <Fallback />
          </div>
        )}
      </div>
    </Suspense>
  );
}
