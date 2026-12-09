// One Monaco model per open code tab, kept across tab switches so undo
// history, folding, cursor and scroll survive. Disposed when the tab closes.
import { useEditor } from '@/state/editor';

const entries = new Map();

/** The `{ model, original, viewState, text }` entry for a tab, created empty on first use. */
export function tabEntry(tabId) {
  let e = entries.get(tabId);
  if (!e) {
    e = { tabId, model: null, original: '', viewState: null };
    entries.set(tabId, e);
  }
  return e;
}

/** The tab entry whose model is `model`, or null. */
export function entryForModel(model) {
  if (!model) return null;
  for (const e of entries.values()) if (e.model === model) return e;
  return null;
}

/** Whether a live model already exists for the tab. */
export function hasLiveModel(tabId) {
  const e = entries.get(tabId);
  return !!e?.model && !e.model.isDisposed();
}

/** Whether a tab with this id is still open in any group. */
export function isTabOpen(tabId) {
  for (const g of useEditor.getState().groups ?? []) {
    if (g.tabs.some((t) => t.id === tabId)) return true;
  }
  return false;
}

/** Number of tab models currently held (for diagnostics/tests). */
export function tabModelCount() {
  let n = 0;
  for (const e of entries.values()) if (e.model && !e.model.isDisposed()) n += 1;
  return n;
}

useEditor.subscribe((s) => {
  if (entries.size === 0) return;
  const open = new Set();
  for (const g of s.groups ?? []) for (const t of g.tabs) open.add(t.id);
  for (const [id, e] of entries) {
    if (open.has(id)) continue;
    try { e.model?.dispose(); } catch {}
    entries.delete(id);
  }
});
