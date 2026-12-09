import React, { useEffect, useRef, useState } from 'react';
import { ChevronRight, FolderGit2, Layers, Terminal, X, FilePlus, FolderPlus, Cloud, CloudUpload, CloudDownload } from 'lucide-react';
import { useProjectSortable, ProjectDragHandle } from '@/components/shell/sortable-projects';
import { FileTree } from './file-tree';
import { useExplorer, isHubProject } from '@/state/explorer';
import { useTerminal } from '@/state/terminal';
import { useEditor } from '@/state/editor';
import {
  ContextMenu,
  ContextMenuTrigger,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuSub,
  ContextMenuSubContent,
  ContextMenuSubTrigger,
} from '@/components/ui/context-menu';
import { toast } from 'sonner';
import { toastError } from '@/lib/toast-error';
import { confirm } from '@/components/confirm-dialog';
import { cn } from '@/lib/utils';
import { IS_WEB } from '@/lib/platform';
import { cloudSyncReady, syncProject } from '@/lib/cloud-sync';
import { usePanelSide } from '@/lib/panel-side';
import { useCoarsePointer } from '@/lib/use-coarse-pointer';
import { useLongPress } from '@/lib/use-long-press';
import { openRowMenu } from '@/lib/open-row-menu';
import { MoreHorizontal } from 'lucide-react';

export function ProjectSection({ project, onOpenFile }) {
  const isHub = isHubProject(project.id);
  const side = usePanelSide();
  const coarse = useCoarsePointer();
  const headerLongPress = useLongPress({ enabled: coarse });
  const emptyZoneLongPress = useLongPress({ enabled: coarse });
  const expanded = useExplorer((s) => !!s.expandedProjects[side]?.[project.id]);
  const toggleProjectExpanded = useExplorer((s) => s.toggleProjectExpanded);
  const toggle = (projectId) => toggleProjectExpanded(side, projectId);
  const removeProject = useExplorer((s) => s.removeProject);
  const highlighted = useExplorer((s) => s.highlightedProjectId === project.id);
  const scrollNonce = useExplorer((s) =>
    s.scrollToProjectId === project.id ? s.scrollToProjectNonce : 0,
  );
  const headerRef = useRef(null);

  useEffect(() => {
    if (highlighted) {
      headerRef.current?.scrollIntoView({ behavior: 'smooth', block: 'center' });
    }
  }, [highlighted]);
  useEffect(() => {
    if (scrollNonce) {
      headerRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' });
    }
  }, [scrollNonce]);
  // Keep FileTree mounted once it's been opened so state (open folders, cache) survives collapse
  const [everExpanded, setEverExpanded] = useState(expanded);
  const fileTreeRef = useRef(null);
  // Same focus-fight guard as file-node.jsx: prevents the context menu's
  // deferred close auto-focus from blurring the inline edit input that
  // requestCreate spawns.
  const editPendingRef = useRef(false);

  const { setNodeRef, style: sortableStyle, dragHandleProps } = useProjectSortable(project.id);

  useEffect(() => {
    if (expanded) setEverExpanded(true);
  }, [expanded]);

  const handleOpenTerminal = async (e) => {
    e.stopPropagation();
    try {
      // Route through useEditor.openTerminal to show the terminal in the
      // bottom panel. Calling createTerminal alone spawns the PTY but never
      // surfaces it in the UI.
      const info = await useTerminal.getState().createTerminal({ cwd: project.root_path, label: project.name });
      useEditor.getState().openTerminal(info.id, project.name);
      toast.success(`Terminal opened in ${project.name}`);
    } catch (err) {
      toastError(null, err);
    }
  };

  const handleRemove = async (e) => {
    e.stopPropagation();
    const ok = await confirm({
      title: `Remove ${project.name} from workspace?`,
      description: 'The folder and its files stay on disk — only the workspace entry is removed.',
      confirmLabel: 'Remove',
      destructive: true,
    });
    if (!ok) return;
    try {
      await removeProject(project.id);
    } catch (err) {
      toastError(null, err);
    }
  };

  // Trigger FileTree.createAndEdit on the project root. If the project is
  // collapsed (FileTree not mounted yet) we expand it first, then poll for
  // the ref to attach across the next few frames — useImperativeHandle only
  // wires up once FileTree's first render commits.
  const requestCreate = async (kind, e) => {
    e?.stopPropagation?.();
    editPendingRef.current = true;
    if (!expanded) toggle(project.id);
    setEverExpanded(true);
    for (let i = 0; i < 30; i++) {
      if (fileTreeRef.current) break;
      await new Promise((r) => requestAnimationFrame(r));
    }
    if (!fileTreeRef.current) {
      editPendingRef.current = false;
      toast.error('File tree not ready yet — try again.');
      return;
    }
    fileTreeRef.current.createAndEdit(project.root_path, kind);
  };

  const handleNewFile = (e) => requestCreate('file', e);
  const handleNewFolder = (e) => requestCreate('folder', e);

  // Per-project cloud sync: only offered on the desktop build once a server
  // URL + verified password exist (Settings › Remote Backend).
  const [cloudReady, setCloudReady] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const refreshCloudReady = () => {
    cloudSyncReady()
      .then(setCloudReady)
      .catch(() => setCloudReady(false));
  };

  const handleSync = async (direction) => {
    if (direction === 'pull') {
      const ok = await confirm({
        title: `Pull “${project.name}” from the cloud?`,
        description:
          "The cloud copy replaces this project's local files — anything that exists only locally is removed. Nothing else on this machine changes.",
        confirmLabel: 'Pull project',
        destructive: true,
      });
      if (!ok) return;
    }
    setSyncing(true);
    const id = toast.loading(
      direction === 'push' ? `Pushing ${project.name}…` : `Pulling ${project.name}…`
    );
    try {
      const msg = await syncProject(direction, project.id);
      toast.success(String(msg), { id });
    } catch (err) {
      toast.error(String(err?.message || err), { id });
    } finally {
      setSyncing(false);
    }
  };

  const projectMenuItems = (
    <>
      <ContextMenuItem onSelect={handleNewFile}>
        <FilePlus className="size-3.5" />
        New File
      </ContextMenuItem>
      <ContextMenuItem onSelect={handleNewFolder}>
        <FolderPlus className="size-3.5" />
        New Folder
      </ContextMenuItem>
      <ContextMenuItem onSelect={() => handleOpenTerminal({ stopPropagation: () => {} })}>
        <Terminal className="size-3.5" />
        Open Terminal Here
      </ContextMenuItem>
      {cloudReady && (
        <>
          <ContextMenuSeparator />
          <ContextMenuSub>
            <ContextMenuSubTrigger disabled={syncing}>
              <Cloud className="size-3.5" />
              Sync with Cloud
            </ContextMenuSubTrigger>
            <ContextMenuSubContent className="w-52">
              <ContextMenuItem onSelect={() => handleSync('push')}>
                <CloudUpload className="size-3.5" />
                Push this project
              </ContextMenuItem>
              <ContextMenuItem onSelect={() => handleSync('pull')}>
                <CloudDownload className="size-3.5" />
                Pull this project
              </ContextMenuItem>
            </ContextMenuSubContent>
          </ContextMenuSub>
        </>
      )}
      {!isHub && (
        <>
          <ContextMenuSeparator />
          <ContextMenuItem
            variant="destructive"
            onSelect={() => handleRemove({ stopPropagation: () => {} })}
          >
            <X className="size-3.5" />
            Remove from Workspace
          </ContextMenuItem>
        </>
      )}
    </>
  );

  // Root drop target: dragging a node onto the project header or the empty zone
  // below the tree moves it to the project ROOT. The tree rows themselves can
  // only drop INTO nested folders — there is no folder row representing the
  // root — so without these zones a file dragged into a folder can never be
  // dragged back out to the top level.
  const [rootDragOver, setRootDragOver] = useState(false);
  const hasRusticDrag = (e) => {
    const t = e.dataTransfer?.types;
    return !!t && (Array.from(t).includes('application/x-rustic-file') || Array.from(t).includes('text/plain'));
  };
  const hasExternalFiles = (e) =>
    Array.from(e.dataTransfer?.types || []).includes('Files');
  const onRootDragOver = (e) => {
    if (!hasRusticDrag(e) && !hasExternalFiles(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = hasExternalFiles(e) ? 'copy' : 'move';
    if (!rootDragOver) setRootDragOver(true);
  };
  const onRootDragLeave = () => {
    if (rootDragOver) setRootDragOver(false);
  };
  const onRootDrop = async (e) => {
    // External OS files dropped on the project header / empty zone: copy them
    // into the project root. Desktop streams bytes via desktop-upload (no OS
    // paths on HTML5 drops); web uses the HTTP upload transport.
    const osFiles = Array.from(e.dataTransfer?.files || []);
    if (osFiles.length > 0) {
      e.preventDefault();
      e.stopPropagation();
      setRootDragOver(false);
      try {
        const count = IS_WEB
          ? await (await import('@/lib/file-transfer')).uploadFileList(project.root_path, osFiles)
          : await (await import('@/lib/desktop-upload')).uploadDroppedFiles(project.root_path, osFiles);
        toast.success(`Added ${count} file${count > 1 ? 's' : ''} to ${project.name}`);
      } catch (err) {
        console.error('[explorer] root drop upload failed:', err);
        toast.error(String(err?.message || err));
      }
      return;
    }

    if (!hasRusticDrag(e)) return;
    e.preventDefault();
    e.stopPropagation();
    setRootDragOver(false);
    const src =
      e.dataTransfer.getData('application/x-rustic-file') ||
      e.dataTransfer.getData('text/plain');
    if (!src) return;
    // Make sure the tree is mounted so its `moveInto` is available.
    if (!fileTreeRef.current) {
      setEverExpanded(true);
      if (!expanded) toggle(project.id);
      for (let i = 0; i < 30; i++) {
        if (fileTreeRef.current) break;
        // eslint-disable-next-line no-await-in-loop
        await new Promise((r) => requestAnimationFrame(r));
      }
    }
    fileTreeRef.current?.moveInto(src);
  };

  return (
    <div ref={setNodeRef} style={sortableStyle} className="flex flex-col border-b border-border/60 last:border-b-0">
      <ContextMenu onOpenChange={(open) => open && refreshCloudReady()}>
        <ContextMenuTrigger asChild>
          <div
            ref={headerRef}
            onClick={() => toggle(project.id)}
            onDragOver={onRootDragOver}
            onDragLeave={onRootDragLeave}
            onDrop={onRootDrop}
            {...headerLongPress}
            data-explorer-node="folder"
            data-explorer-dir={project.root_path}
            className={cn(
              'group/project sticky top-0 z-10 flex h-7 cursor-pointer items-center gap-1 border-b border-border/60 bg-muted/60 px-2 text-[11px] font-semibold uppercase tracking-wide text-foreground/90 backdrop-blur hover:bg-muted/80',
              coarse && 'touch-longpress h-9',
              rootDragOver && 'bg-primary/15 ring-1 ring-inset ring-primary/40',
              highlighted && 'animate-pulse bg-primary/20 ring-1 ring-inset ring-primary/60'
            )}
            title={rootDragOver ? 'Drop to move to project root' : undefined}
          >
            {/* Drag handle — dragging only starts from here so clicking the header
                still toggles the project and the action buttons keep working. */}
            {!isHub && <ProjectDragHandle dragHandleProps={dragHandleProps} />}
            <ChevronRight
              className="size-3 shrink-0 transition-transform duration-200 ease-in-out"
              style={{ transform: expanded ? 'rotate(90deg)' : 'rotate(0deg)' }}
            />
            {isHub ? <Layers className="size-3 shrink-0" /> : <FolderGit2 className="size-3 shrink-0" />}
            <span className="min-w-0 flex-1 truncate">{project.name}</span>
            {coarse ? (
              <button
                type="button"
                aria-label={`Actions for ${project.name}`}
                className="ml-auto flex size-8 shrink-0 items-center justify-center rounded text-muted-foreground active:bg-foreground/10"
                onPointerDown={(e) => e.stopPropagation()}
                onClick={(e) => {
                  useExplorer.getState().setLastSelectedNode({
                    path: project.root_path,
                    isDir: true,
                  });
                  openRowMenu(e, '[data-explorer-node]');
                }}
              >
                <MoreHorizontal className="size-4" />
              </button>
            ) : (
              <div className="ml-auto flex items-center gap-0.5 opacity-0 transition-opacity group-hover/project:opacity-100 focus-visible:opacity-100 focus-within:opacity-100">
              <button
                onClick={handleNewFile}
                title="New file in project root"
                className="flex size-5 items-center justify-center rounded hover:bg-foreground/10"
              >
                <FilePlus className="size-3" />
              </button>
              <button
                onClick={handleNewFolder}
                title="New folder in project root"
                className="flex size-5 items-center justify-center rounded hover:bg-foreground/10"
              >
                <FolderPlus className="size-3" />
              </button>
              <button
                onClick={handleOpenTerminal}
                title="Open terminal in project root"
                className="flex size-5 items-center justify-center rounded hover:bg-foreground/10"
              >
                <Terminal className="size-3" />
              </button>
              {!isHub && (
                <button
                  onClick={handleRemove}
                  title="Remove project from workspace"
                  className="flex size-5 items-center justify-center rounded hover:bg-destructive/20 hover:text-destructive"
                >
                  <X className="size-3" />
                </button>
              )}
              </div>
            )}
          </div>
        </ContextMenuTrigger>
        <ContextMenuContent
          className="w-52"
          onCloseAutoFocus={(e) => {
            if (editPendingRef.current) {
              editPendingRef.current = false;
              e.preventDefault();
            }
          }}
        >
          {projectMenuItems}
        </ContextMenuContent>
      </ContextMenu>
      <div
        style={{
          display: 'grid',
          gridTemplateRows: expanded ? '1fr' : '0fr',
          transition: 'grid-template-rows 200ms ease',
        }}
      >
        <div style={{ overflow: 'hidden' }}>
          {everExpanded && (
            <>
              <FileTree ref={fileTreeRef} rootPath={project.root_path} onOpenFile={onOpenFile} />
              {/* Right-clickable empty zone at the bottom of every expanded
                  project. Targets the project root so users can create
                  top-level files/folders without having to right-click a
                  sibling node first. Keep this tall enough to be an obvious
                  click target but small enough not to push other projects
                  far out of view. */}
              <ContextMenu onOpenChange={(open) => open && refreshCloudReady()}>
                <ContextMenuTrigger asChild>
                  <div
                    className={cn(
                      'h-16 w-full',
                      coarse && 'touch-longpress',
                      rootDragOver && 'bg-primary/10 ring-1 ring-inset ring-primary/30'
                    )}
                    onDragOver={onRootDragOver}
                    onDragLeave={onRootDragLeave}
                    onDrop={onRootDrop}
                    {...emptyZoneLongPress}
                    data-explorer-dir={project.root_path}
                    title={rootDragOver ? 'Drop to move to project root' : undefined}
                    onClick={() => {
                      useExplorer.getState().setLastSelectedNode({
                        path: project.root_path,
                        isDir: true,
                      });
                    }}
                    onContextMenu={() => {
                      useExplorer.getState().setLastSelectedNode({
                        path: project.root_path,
                        isDir: true,
                      });
                    }}
                  />
                </ContextMenuTrigger>
                <ContextMenuContent
                  className="w-52"
                  onCloseAutoFocus={(e) => {
                    if (editPendingRef.current) {
                      editPendingRef.current = false;
                      e.preventDefault();
                    }
                  }}
                >
                  {projectMenuItems}
                </ContextMenuContent>
              </ContextMenu>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
