import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Copy, ShieldCheck, ShieldOff } from 'lucide-react';
import { toast } from 'sonner';
import { Switch } from '@/components/ui/switch';
import { useBrowser } from '@/state/browser';
import { IS_WEB } from '@/lib/platform';

const LOOPBACK = ['localhost', '127.0.0.1', '0.0.0.0', '::1', '[::1]'];

/** Loopback dev-server ports among the open browser tabs. */
function loopbackPorts(tabs) {
  const ports = new Set();
  for (const tab of tabs) {
    try {
      const u = new URL(tab.url);
      if ((u.protocol === 'http:' || u.protocol === 'https:') && LOOPBACK.includes(u.hostname)) {
        ports.add(Number(u.port || (u.protocol === 'https:' ? 443 : 80)));
      }
    } catch {
      /* not a URL */
    }
  }
  return [...ports].sort((a, b) => a - b);
}

// Web-only, path mode: "Open in my browser" runs a dev server sandboxed (opaque
// origin, so it can't call the IDE as you) under a per-port base URL. A port
// marked trusted runs unsandboxed under /proxy/<port>/ for apps that need
// cookies, storage or service workers.
export function PathPreviewList({ tabs }) {
  const tunnelMode = useBrowser((s) => s.tunnelMode);
  const previewDomain = useBrowser((s) => s.previewDomain);
  const ports = loopbackPorts(tabs || []);
  const key = ports.join(',');
  const [info, setInfo] = useState({});

  useEffect(() => {
    if (!IS_WEB || !ports.length) return undefined;
    let live = true;
    Promise.all(ports.map((port) => invoke('preview_info', { port }).catch(() => null))).then(
      (rows) => {
        if (!live) return;
        const next = {};
        rows.forEach((r) => {
          if (r) next[r.port] = r;
        });
        setInfo(next);
      },
    );
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key]);

  if (!IS_WEB || tunnelMode !== 'path' || previewDomain || !ports.length) return null;

  const toggle = async (port, trusted) => {
    try {
      await invoke('set_preview_trusted', { port, trusted });
      const r = await invoke('preview_info', { port });
      setInfo((s) => ({ ...s, [port]: r }));
    } catch (e) {
      toast.error(`Could not update port ${port}: ${e?.message || e}`);
    }
  };

  return (
    <div className="mt-2 border-t border-ink/[0.06] pt-2">
      <p className="mb-1 px-1 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
        Previews in my browser
      </p>
      {ports.map((port) => {
        const row = info[port];
        const base = row ? `${window.location.origin}${row.base}` : '';
        return (
          <div key={port} className="flex flex-col gap-0.5 rounded-md px-2 py-1 hover:bg-muted">
            <div className="flex items-center gap-2">
              <span className="w-9 shrink-0 text-[11px] tabular-nums text-muted-foreground">:{port}</span>
              <span className="flex min-w-0 flex-1 items-center gap-1 text-xs text-foreground">
                {row?.trusted ? (
                  <ShieldOff className="size-3.5 shrink-0 text-muted-foreground" />
                ) : (
                  <ShieldCheck className="size-3.5 shrink-0 text-primary/70" />
                )}
                {row?.trusted ? 'Trusted (unsandboxed)' : 'Sandboxed'}
              </span>
              <Switch
                checked={!!row?.trusted}
                disabled={!row}
                onCheckedChange={(v) => toggle(port, v)}
                title="Trusted: runs on the IDE origin with cookies and storage. Only for code you trust."
              />
            </div>
            {base && (
              <div className="flex items-center gap-1 pl-11">
                <span
                  className="min-w-0 flex-1 truncate text-[11px] text-muted-foreground"
                  title={`Base URL to configure in the dev server: ${base}`}
                >
                  base: {row.base}
                </span>
                <button
                  title="Copy base URL (set it as the dev server's base path)"
                  onClick={() => navigator.clipboard?.writeText(base)}
                  className="shrink-0 rounded p-1 text-muted-foreground hover:bg-ink/10 hover:text-foreground"
                >
                  <Copy className="size-3" />
                </button>
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}
