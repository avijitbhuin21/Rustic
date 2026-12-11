// Settings → Browser: the bundled Automedon browser (on/off, status, profiles, chats holding tabs).
import React, { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Globe, Loader2, Pencil, Plus, RefreshCw, Trash2, Check, X, MessageSquare } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Badge } from '@/components/ui/badge';
import { Switch } from '@/components/ui/switch';
import { Skeleton } from '@/components/ui/skeleton';
import {
  Dialog, DialogContent, DialogHeader, DialogTitle, DialogFooter, DialogDescription,
} from '@/components/ui/dialog';
import { toast } from 'sonner';
import { toastError } from '@/lib/toast-error';
import { isTauriAvailable } from '@/lib/platform';
import { SettingsSection, SettingRow, RowGroup } from './setting-row';

/** "3 days ago"-style label for a unix-seconds timestamp; empty when never. */
function ago(secs) {
  if (!secs) return '';
  const d = Math.max(0, Date.now() / 1000 - secs);
  if (d < 90) return 'just now';
  if (d < 5400) return `${Math.round(d / 60)} min ago`;
  if (d < 129600) return `${Math.round(d / 3600)} h ago`;
  return `${Math.round(d / 86400)} days ago`;
}

/** Create or rename dialog for one profile. */
function ProfileDialog({ open, profile, onClose, onSaved }) {
  const [name, setName] = useState('');
  const [owner, setOwner] = useState('');
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    if (open) {
      setName(profile?.name ?? '');
      setOwner(profile?.owner ?? '');
    }
  }, [open, profile]);
  const save = async () => {
    if (!name.trim()) return;
    setBusy(true);
    try {
      const args = profile
        ? { profile: profile.id, name: name.trim(), owner: owner.trim() }
        : { name: name.trim(), ...(owner.trim() ? { owner: owner.trim() } : {}) };
      await invoke('medon_profile_op', { op: profile ? 'rename' : 'create', args });
      toast.success(profile ? 'Profile updated' : 'Profile created');
      onSaved();
      onClose();
    } catch (e) {
      toastError(profile ? 'Could not update the profile' : 'Could not create the profile', e);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog open={open} onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="sm:max-w-sm">
        <DialogHeader>
          <DialogTitle>{profile ? 'Edit profile' : 'New profile'}</DialogTitle>
          <DialogDescription>
            Each profile has its own logins and saved tabs. Agents pick it by name or owner ("use Priya's profile").
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-3">
          <div className="space-y-1">
            <label className="text-[12px] text-muted-foreground" htmlFor="bp-name">Name</label>
            <Input id="bp-name" value={name} autoFocus onChange={(e) => setName(e.target.value)} placeholder="Work" />
          </div>
          <div className="space-y-1">
            <label className="text-[12px] text-muted-foreground" htmlFor="bp-owner">Owner (optional)</label>
            <Input id="bp-owner" value={owner} onChange={(e) => setOwner(e.target.value)} placeholder="Priya" />
          </div>
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={onClose} disabled={busy}>Cancel</Button>
          <Button onClick={save} disabled={busy || !name.trim()}>
            {busy && <Loader2 className="mr-1.5 size-3.5 animate-spin" />}
            {profile ? 'Save' : 'Create'}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function BrowserSettings() {
  const [status, setStatus] = useState(null);
  const [profiles, setProfiles] = useState(null);
  const [loading, setLoading] = useState(false);
  const [editing, setEditing] = useState(undefined);
  const [deleting, setDeleting] = useState(null);
  const [deleteBusy, setDeleteBusy] = useState(false);

  const refresh = useCallback(async () => {
    if (!isTauriAvailable()) return;
    setLoading(true);
    try {
      const [s, p] = await Promise.all([invoke('medon_status'), invoke('medon_list_profiles')]);
      setStatus(s);
      setProfiles(Array.isArray(p) ? p : []);
    } catch (e) {
      toastError('Could not read the browser status', e);
    } finally {
      setLoading(false);
    }
  }, []);
  useEffect(() => { refresh(); }, [refresh]);

  const setEnabled = async (enabled) => {
    try {
      await invoke('medon_set_enabled', { enabled });
      refresh();
    } catch (e) {
      toastError(null, e);
    }
  };

  const confirmDelete = async (force) => {
    if (!deleting) return;
    setDeleteBusy(true);
    try {
      await invoke('medon_profile_op', { op: 'delete', args: { profile: deleting.id, ...(force ? { force: true } : {}) } });
      toast.success(`Deleted "${deleting.name}"`);
      setDeleting(null);
      refresh();
    } catch (e) {
      const msg = String(e?.message ?? e);
      if (!force && /in use|tabs open|force/i.test(msg)) {
        setDeleting((d) => d && { ...d, inUse: msg });
      } else {
        toastError('Could not delete the profile', e);
      }
    } finally {
      setDeleteBusy(false);
    }
  };

  const installed = !!status?.binary;
  const on = installed && status?.enabled;

  return (
    <div className="space-y-6">
      <SettingsSection title="Browser">
        <SettingRow
          label="Built-in browser"
          description="Automedon. Agents use it for browser work unless you name another tool. Each chat gets its own tabs."
        >
          {status === null ? (
            <Skeleton className="h-5 w-9" />
          ) : (
            <Switch checked={on} disabled={!installed} onCheckedChange={setEnabled} aria-label="Built-in browser" />
          )}
        </SettingRow>
        <div className="flex items-center gap-2 py-3 text-[12px] text-muted-foreground">
          <Globe className="size-3.5 shrink-0 text-primary" />
          {status === null ? (
            <Skeleton className="h-3.5 w-48" />
          ) : installed ? (
            <>
              <span className="truncate">{status.version || 'medon'}</span>
              <Badge variant="outline" className="h-5 text-[10px]">{status.running ? 'running' : 'starts on first use'}</Badge>
            </>
          ) : (
            <span>Not installed: the medon binary was not found next to Rustic (set MEDON_BIN to use a local build).</span>
          )}
          <Button
            size="icon-sm" variant="ghost" className="ml-auto size-7" title="Refresh"
            onClick={refresh} disabled={loading}
          >
            <RefreshCw className={loading ? 'size-3.5 animate-spin' : 'size-3.5'} />
          </Button>
        </div>
      </SettingsSection>

      <RowGroup
        title="Profiles"
        actions={
          <Button
            size="sm" variant="outline" className="h-7 gap-1.5 text-xs"
            disabled={!on} onClick={() => setEditing(null)}
          >
            <Plus className="size-3.5" /> New profile
          </Button>
        }
      >
        {profiles === null ? (
          [0, 1].map((i) => (
            <div key={i} className="flex items-center gap-2 px-3 py-2.5">
              <Skeleton className="h-3.5 w-32" /><span className="flex-1" /><Skeleton className="h-3.5 w-16" />
            </div>
          ))
        ) : (
          profiles.map((p) => (
            <div key={p.id} className="flex items-center gap-2 px-3 py-2.5 text-[13px]">
              <span
                className="size-2.5 shrink-0 rounded-full border border-border"
                style={p.color ? { background: p.color } : undefined}
              />
              <span className="truncate">{p.name}</span>
              {p.owner && <span className="truncate text-[12px] text-muted-foreground">{p.owner}</span>}
              {p.id === 'default' && <Badge variant="secondary" className="h-5 text-[10px]">default</Badge>}
              <span className="flex-1" />
              <span className="text-[11px] text-muted-foreground">{ago(p.last_used)}</span>
              <Button
                size="icon-sm" variant="ghost" className="size-7 text-muted-foreground hover:text-foreground"
                title="Edit" disabled={!on} onClick={() => setEditing(p)}
              >
                <Pencil className="size-3.5" />
              </Button>
              {p.id !== 'default' && (
                <Button
                  size="icon-sm" variant="ghost" className="size-7 text-muted-foreground hover:text-destructive"
                  title="Delete" disabled={!on} onClick={() => setDeleting(p)}
                >
                  <Trash2 className="size-3.5" />
                </Button>
              )}
            </div>
          ))
        )}
      </RowGroup>

      <RowGroup title="Chats with browser tabs">
        {!status?.sessions?.length ? (
          <div className="px-3 py-2.5 text-[12px] text-muted-foreground">No chat is using the browser right now.</div>
        ) : (
          status.sessions.map((s) => (
            <div key={s.task_id} className="flex items-center gap-2 px-3 py-2.5 text-[13px]">
              <MessageSquare className="size-3.5 shrink-0 text-primary" />
              <span className="truncate">{s.title || s.task_id}</span>
            </div>
          ))
        )}
      </RowGroup>
      <p className="text-[11px] text-muted-foreground">
        Profiles live in {status?.profiles_root || 'the app data folder'} and are never included in cloud sync.
      </p>

      <ProfileDialog
        open={editing !== undefined}
        profile={editing || null}
        onClose={() => setEditing(undefined)}
        onSaved={refresh}
      />
      <Dialog open={!!deleting} onOpenChange={(o) => !o && setDeleting(null)}>
        <DialogContent className="sm:max-w-sm">
          <DialogHeader>
            <DialogTitle>Delete "{deleting?.name}"?</DialogTitle>
            <DialogDescription>
              {deleting?.inUse
                ? `An agent has tabs open in this profile. Deleting closes them. (${deleting.inUse})`
                : 'Its logins and saved tabs are removed for good.'}
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="ghost" onClick={() => setDeleting(null)} disabled={deleteBusy}>
              <X className="mr-1 size-3.5" /> Cancel
            </Button>
            <Button variant="destructive" onClick={() => confirmDelete(!!deleting?.inUse)} disabled={deleteBusy}>
              {deleteBusy ? <Loader2 className="mr-1.5 size-3.5 animate-spin" /> : <Check className="mr-1 size-3.5" />}
              {deleting?.inUse ? 'Delete anyway' : 'Delete'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
