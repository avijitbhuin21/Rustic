import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Brain,
  Check,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Copy,
  FileText,
  HelpCircle,
  Image as ImageIcon,
  Loader2,
  Target,
  Trash2,
  Users,
  X,
} from 'lucide-react';
import { splitFileMentions, stripFileRefsFooter, openFileMention } from '@/lib/file-mentions';
import { motion, AnimatePresence } from 'framer-motion';
import { useAgent, fetchImageDataUrl } from '@/state/agent';
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog';
import { ToolCallCard } from './tool-call-card';
import { AskUserInline, AskUserFromTranscript } from './ask-user-inline';
import { cn } from '@/lib/utils';
import { useRelativeTime } from '@/lib/relative-time';
import { activeChatRoot } from '@/lib/file-links';
import { MarkdownBlock } from './markdown-block';
import { coalesceTextBlocks } from '@/lib/coalesce-text-blocks';
import { ChatGalleryViewer } from './chat-image-gallery';


const panelVariants = {
  hidden: { opacity: 0, height: 0 },
  visible: {
    opacity: 1,
    height: 'auto',
    transition: { duration: 0.25, ease: [0.2, 0.65, 0.3, 0.9] },
  },
  exit: {
    opacity: 0,
    height: 0,
    transition: { duration: 0.2, ease: [0.2, 0.65, 0.3, 0.9] },
  },
};

// Fetches the untruncated value of one field on a slimmed block, once
// `enabled` turns true (the row was expanded / the user asked for the rest).
// Blocks under the DTO's cut-off never carry `truncated`, so this is a no-op
// for almost every row.
function useFullBlockField(block, field, enabled) {
  const [full, setFull] = useState(null);
  const truncated =
    !!block?.truncated &&
    !!block?.truncatedTaskId &&
    typeof block?.truncatedSortOrder === 'number' &&
    typeof block?.block_index === 'number';

  useEffect(() => {
    if (!enabled || !truncated || full !== null) return;
    let cancelled = false;
    fetchMessageBlock(block.truncatedTaskId, block.truncatedSortOrder, block.block_index).then(
      (b) => {
        const value = b?.[field];
        if (!cancelled && typeof value === 'string') setFull(value);
      },
    );
    return () => {
      cancelled = true;
    };
  }, [enabled, truncated, full, field, block]);

  return { full, truncated };
}

// One assistant text block. Oversized replies arrive cut by the transcript
// DTO; the rest is pulled in on request rather than on load.
function AssistantTextBlock({ block, isStreamingBlock }) {
  const [wantFull, setWantFull] = useState(false);
  const { full, truncated } = useFullBlockField(block, 'text', wantFull);
  const text = full ?? block.text;
  return (
    <div className="group/textblock relative py-1 pl-7">
      <MarkdownBlock text={text} />
      {isStreamingBlock && (
        <span className="ml-1 inline-block size-1.5 animate-pulse rounded-full bg-foreground/60 align-middle" />
      )}
      {truncated && full === null && (
        <button
          type="button"
          onClick={() => setWantFull(true)}
          className="mt-1 text-[11px] text-muted-foreground underline decoration-dotted hover:text-foreground"
        >
          {wantFull ? 'Loading…' : 'Show full message'}
        </button>
      )}
      {!isStreamingBlock && text && (
        <div className="absolute right-0 top-0 opacity-0 transition-opacity focus-within:opacity-100 group-hover/textblock:opacity-100 touch-reveal">
          <CopyButton text={text} />
        </div>
      )}
    </div>
  );
}

// Borderless row for an extended-thinking block. Auto-opens while streaming so
// the user can watch the thought form, collapses to a one-line "Reasoned for
// Ns" once `done` flips true. Sits visually on the turn's dashed connecting
// line via a punch-through bg on the icon wrapper.
function ThinkingRow({ text, done, interrupted, durationSecs, block }) {
  const [open, setOpen] = useState(false);
  const { full } = useFullBlockField(block, 'thinking', open);
  const body = full ?? text;
  return (
    <div className="flex flex-col">
      <button
        type="button"
        onClick={() => setOpen((o) => !o)}
        className="group flex w-full items-center gap-2 rounded-md py-1 pr-2 text-left text-xs hover:bg-foreground/[0.04]"
      >
        <span className="relative z-10 flex shrink-0 bg-sidebar">
          {/* Inner overlay matches the row's group-hover tint so the icon
              blends with the rest of the row on hover. Outer stays opaque
              (bg-sidebar) so the dashed turn-rail stays hidden behind it. */}
          <span className="flex items-center justify-center px-0.5 group-hover:bg-foreground/[0.04]">
            {done ? (
              <Brain className="size-4 text-muted-foreground" />
            ) : (
              <Loader2 className="size-4 animate-spin text-info" />
            )}
          </span>
        </span>
        <span className="min-w-0 flex-1 truncate font-medium text-muted-foreground">
          {interrupted ? 'Thinking stopped' : done ? `Reasoned for ${durationSecs ?? 0}s` : 'Thinking…'}
        </span>
        <ChevronDown
          className={cn(
            'size-3 shrink-0 text-muted-foreground/60 transition-transform duration-200',
            !open && '-rotate-90',
          )}
        />
      </button>
      <AnimatePresence initial={false}>
        {open && body && (
          <motion.div
            variants={panelVariants}
            initial="hidden"
            animate="visible"
            exit="exit"
            className="overflow-hidden"
          >
            <div className="ml-2 mt-1 mb-1 pl-5">
              <pre className="whitespace-pre-wrap break-words font-sans text-[12px] italic leading-relaxed text-muted-foreground">
                {body}
              </pre>
            </div>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}

// Full-screen image viewer shared by SentAttachmentChip and ImageAttachment.
// DialogContent already provides its own portal + overlay; we strip its card
// chrome (bg/padding/ring/size limits) so the image takes the whole viewport.
// Radix handles overlay-click and Escape natively — no custom dismiss wiring
// needed beyond the explicit close button.
function ImageLightbox({ open, onOpenChange, src, alt, onPrev, onNext, position }) {
  useEffect(() => {
    if (!open || (!onPrev && !onNext)) return undefined;
    const onKey = (e) => {
      if (e.key === 'ArrowLeft' && onPrev) { e.preventDefault(); onPrev(); }
      else if (e.key === 'ArrowRight' && onNext) { e.preventDefault(); onNext(); }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onPrev, onNext]);

  const navBtn = 'fixed top-1/2 z-[60] flex size-11 -translate-y-1/2 items-center justify-center rounded-full bg-background/70 text-foreground shadow-md backdrop-blur hover:bg-background disabled:pointer-events-none disabled:opacity-30';
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        showCloseButton={false}
        className="w-screen max-w-[100vw] gap-0 border-none bg-transparent p-0 ring-0 shadow-none sm:max-w-[100vw]"
      >
        <DialogTitle className="sr-only">Image Viewer</DialogTitle>
        <div
          className="flex h-screen w-screen cursor-zoom-out items-center justify-center p-6"
          onClick={() => onOpenChange(false)}
        >
          {src ? (
            <img
              src={src}
              alt={alt || 'attachment'}
              onClick={(e) => e.stopPropagation()}
              className="max-h-[92vh] max-w-[92vw] cursor-default rounded-md object-contain shadow-2xl"
            />
          ) : (
            <Loader2 className="size-8 animate-spin text-muted-foreground" />
          )}
        </div>
        {position && position.total > 1 && (
          <>
            <button
              type="button"
              onClick={onPrev}
              disabled={!onPrev}
              aria-label="Previous image"
              className={cn(navBtn, 'left-4')}
            >
              <ChevronLeft className="size-6" />
            </button>
            <button
              type="button"
              onClick={onNext}
              disabled={!onNext}
              aria-label="Next image"
              className={cn(navBtn, 'right-4')}
            >
              <ChevronRight className="size-6" />
            </button>
            <div className="fixed bottom-4 left-1/2 z-[60] -translate-x-1/2 rounded-full bg-background/70 px-3 py-1 text-[12px] tabular-nums text-foreground shadow-md backdrop-blur">
              {position.index + 1} / {position.total}
            </div>
          </>
        )}
        <button
          type="button"
          onClick={() => onOpenChange(false)}
          aria-label="Close image"
          className="fixed right-4 top-4 z-[60] flex size-10 items-center justify-center rounded-full bg-background/70 text-foreground shadow-md backdrop-blur hover:bg-background"
        >
          <X className="size-5" />
        </button>
      </DialogContent>
    </Dialog>
  );
}

// Every image in a transcript, in chat order, so the lightbox can step across
// turns. Built from row data rather than the DOM because the transcript is
// virtualized — off-screen turns aren't mounted. Items are matched by object
// identity (the attachment / block object), which both the list and the
// rendered thumbnails derive from the same turn data.
const ChatImagesContext = React.createContext(null);

/** Collect user attachments and assistant image blocks from transcript rows, in order. */
function collectChatImages(rows) {
  const out = [];
  for (const row of rows || []) {
    const turn = row?.turn;
    if (!turn) continue;
    const userTs = turn.user?.timestamp || null;
    const imgPaths = turn.user ? attachedImagePaths(turn.user) : [];
    (turn.user?.attachments || []).forEach((att, i) => {
      if (att && (att.url || att.src || att.deferred)) {
        out.push({
          ref: att,
          att,
          alt: att.name,
          rowKey: row.key,
          role: 'user',
          timestamp: userTs,
          path: att.path || att.relativePath || imgPaths[i] || null,
        });
      }
    });
    for (const entry of turn.blocks || []) {
      const block = entry?.block;
      if (block?.type !== 'image') continue;
      const url = block.source?.url || block.url;
      if (url) {
        out.push({
          ref: block,
          att: { url },
          alt: undefined,
          rowKey: row.key,
          role: 'assistant',
          timestamp: entry?.timestamp || userTs,
          path: block.path || null,
        });
      }
    }
  }
  return out;
}

/** Provide a shared, navigable image viewer for every image in the given transcript rows. */
export function ChatImageGalleryProvider({ rows, onGoToRow, children }) {
  const items = useMemo(() => collectChatImages(rows), [rows]);
  const [current, setCurrent] = useState(null);
  const [srcs, setSrcs] = useState(() => new Map());
  const remember = React.useCallback(
    (ref, url) => setSrcs((m) => (m.get(ref) === url ? m : new Map(m).set(ref, url))),
    [],
  );
  const index = current ? items.findIndex((it) => it.ref === current) : -1;

  const ctx = useMemo(() => ({
    has: (ref) => items.some((it) => it.ref === ref),
    open: (ref, knownSrc) => {
      if (knownSrc) remember(ref, knownSrc);
      setCurrent(ref);
    },
  }), [items, remember]);

  return (
    <ChatImagesContext.Provider value={ctx}>
      {children}
      <ChatGalleryViewer
        items={items}
        index={index}
        srcs={srcs}
        onRemember={remember}
        onSelect={(i) => setCurrent(items[i]?.ref ?? null)}
        onClose={() => setCurrent(null)}
        onGoToMessage={(it) => {
          setCurrent(null);
          if (it?.rowKey != null) onGoToRow?.(it.rowKey);
        }}
      />
    </ChatImagesContext.Provider>
  );
}

// Resolves the `src` for an attachment whose payload the transcript deferred.
// The DTO ships only coordinates (`taskId` / `sortOrder` / `blockIndex`); the
// real base64 is fetched the first time the thumbnail is actually near the
// viewport, so opening a task with 300 screenshots costs nothing until the user
// scrolls to them. Returns the src to render, plus the ref to attach to the
// element being observed.
function useDeferredImageSrc(att) {
  const [src, setSrc] = useState(att?.url || att?.src || null);
  const holderRef = useRef(null);
  const wanted = !!att?.deferred && !src;

  useEffect(() => {
    if (!wanted) return;
    const node = holderRef.current;
    let cancelled = false;
    const load = () => {
      fetchImageDataUrl(att.taskId, att.sortOrder, att.blockIndex, att.mediaType).then((url) => {
        if (!cancelled && url) setSrc(url);
      });
    };
    // No IntersectionObserver (jsdom, very old webview) → just load eagerly;
    // a missing thumbnail is worse than an early fetch.
    if (!node || typeof IntersectionObserver === 'undefined') {
      load();
      return () => {
        cancelled = true;
      };
    }
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) {
          io.disconnect();
          load();
        }
      },
      { rootMargin: '400px' },
    );
    io.observe(node);
    return () => {
      cancelled = true;
      io.disconnect();
    };
  }, [wanted, att?.taskId, att?.sortOrder, att?.blockIndex, att?.mediaType]);

  return { src, holderRef };
}

// Read-only attachment chip for SENT user messages — mirrors the prompt
// box's AttachmentChip styling so a sent message visually echoes what the
// user just typed, but drops the remove (X) button and surfaces the
// image's natural dimensions next to the filename. Click anywhere on the
// chip body to open the same full-screen lightbox.
function SentAttachmentChip({ attachment, src: srcProp, name }) {
  const [open, setOpen] = useState(false);
  const [dims, setDims] = useState(null);
  const gallery = React.useContext(ChatImagesContext);
  const att = attachment || (srcProp ? { url: srcProp } : null);
  const { src, holderRef } = useDeferredImageSrc(att);
  const label = name || attachment?.name;
  if (!src && !att?.deferred) return null;
  const inGallery = !!(gallery && attachment && gallery.has(attachment));
  const openViewer = () => {
    if (inGallery) gallery.open(attachment, src);
    else if (src) setOpen(true);
  };
  return (
    <>
      <div
        ref={holderRef}
        className="group relative inline-flex items-stretch overflow-hidden rounded-md border border-border/60 bg-muted/40"
        title={label || 'attachment'}
      >
        <button
          type="button"
          onClick={openViewer}
          aria-label={`Open ${label || 'attachment'} full size`}
          className="flex cursor-zoom-in items-center gap-1.5 px-1 py-1 pr-2 text-left hover:bg-muted/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring/60"
        >
          {src ? (
            <img
              src={src}
              alt={label || 'attachment'}
              onLoad={(e) => {
                const t = e.currentTarget;
                if (t.naturalWidth && t.naturalHeight) {
                  setDims({ w: t.naturalWidth, h: t.naturalHeight });
                }
              }}
              className="size-8 shrink-0 rounded object-cover"
            />
          ) : (
            <span className="flex size-8 shrink-0 items-center justify-center rounded bg-muted">
              <ImageIcon className="size-3.5 animate-pulse text-muted-foreground" />
            </span>
          )}
          <span className="max-w-[140px] truncate text-[11px] text-foreground/80">
            {label || 'image'}
          </span>
          {dims && (
            <span className="shrink-0 text-[10px] tabular-nums text-muted-foreground">
              {dims.w}×{dims.h}
            </span>
          )}
        </button>
      </div>
      {!inGallery && <ImageLightbox open={open} onOpenChange={setOpen} src={src} alt={label} />}
    </>
  );
}

function ImageAttachment({ src: srcProp, alt, attachment, galleryRef }) {
  const [open, setOpen] = useState(false);
  const gallery = React.useContext(ChatImagesContext);
  const att = attachment || (srcProp ? { url: srcProp } : null);
  const { src, holderRef } = useDeferredImageSrc(att);
  if (!src && !att?.deferred) return null;
  const inGallery = !!(gallery && galleryRef && gallery.has(galleryRef));
  return (
    <>
      <button
        ref={holderRef}
        type="button"
        onClick={() => {
          if (inGallery) gallery.open(galleryRef, src);
          else if (src) setOpen(true);
        }}
        aria-label={`Open ${alt || 'attachment'} full size`}
        className="my-1 block cursor-zoom-in overflow-hidden rounded-md border border-border bg-background transition-opacity hover:opacity-90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/60"
      >
        {src ? (
          <img
            src={src}
            alt={alt || 'attachment'}
            className="max-h-48 object-contain"
          />
        ) : (
          <span className="flex h-24 w-40 items-center justify-center">
            <ImageIcon className="size-5 animate-pulse text-muted-foreground" />
          </span>
        )}
      </button>
      {!inGallery && <ImageLightbox open={open} onOpenChange={setOpen} src={src} alt={alt} />}
    </>
  );
}

// Collapses user messages longer than 3 lines and animates the expand toggle.
// Measures the natural height on first paint (useLayoutEffect runs before
// browser paint, so the user never sees the un-collapsed flash), then drives
// the wrapper height via framer-motion. The first render returns a plain div
// so the initial measured → collapsed transition isn't animated; subsequent
// expand / collapse interactions DO animate.
/** Renders user text with `@path` references as clickable links that open the file. */
function MentionText({ text, fileRefs, projectRoot }) {
  if (!fileRefs || fileRefs.length === 0) return text;
  return splitFileMentions(text, fileRefs).map((seg, i) =>
    seg.type === 'file' ? (
      <button
        key={i}
        type="button"
        onClick={() => openFileMention(projectRoot || activeChatRoot(), seg.path)}
        title={`Open ${seg.path}`}
        className="rounded-sm bg-muted-foreground/15 px-0.5 text-foreground underline decoration-muted-foreground/50 underline-offset-2 hover:bg-muted-foreground/25"
      >
        @{seg.path}
      </button>
    ) : (
      <React.Fragment key={i}>{seg.text}</React.Fragment>
    ),
  );
}

/** Chips for referenced files that weren't mentioned inline (older messages). */
function LooseFileRefs({ text, fileRefs, projectRoot }) {
  const loose = (fileRefs || []).filter((p) => !(text || '').includes(`@${p}`));
  if (loose.length === 0) return null;
  return (
    <div className="mt-1.5 flex flex-wrap gap-1">
      {loose.map((p) => (
        <button
          key={p}
          type="button"
          onClick={() => openFileMention(projectRoot || activeChatRoot(), p)}
          title={`Open ${p}`}
          className="inline-flex max-w-full items-center gap-1 truncate rounded-md border border-border/60 bg-background/40 px-1.5 py-0.5 text-[11px] text-muted-foreground hover:text-foreground"
        >
          <FileText className="size-3 shrink-0" />
          <span className="truncate">{p}</span>
        </button>
      ))}
    </div>
  );
}

function CollapsibleUserText({ text, actions, fileRefs, looseRefs, projectRoot }) {
  const [expanded, setExpanded] = useState(false);
  const innerRef = useRef(null);
  const [heights, setHeights] = useState(null);

  useLayoutEffect(() => {
    const inner = innerRef.current;
    if (!inner) return;
    const full = inner.scrollHeight;
    const styles = window.getComputedStyle(inner);
    const lh = parseFloat(styles.lineHeight) || 20;
    const collapsed = Math.ceil(lh * 3);
    setHeights({
      full,
      collapsed,
      canCollapse: full > collapsed + 2,
    });
  }, [text]);

  const canCollapse = heights?.canCollapse ?? false;
  const showCollapsed = canCollapse && !expanded;

  if (!heights) {
    return (
      <div
        ref={innerRef}
        className="whitespace-pre-wrap break-words text-xs leading-relaxed text-foreground [overflow-wrap:anywhere]"
      >
        <MentionText text={text} fileRefs={fileRefs} projectRoot={projectRoot} />
      </div>
    );
  }

  // The action row at the bottom hosts both the Show more / Show less toggle
  // (when the text is collapsible) and any caller-supplied `actions` (copy +
  // revert in the user-message header). Rendered as a single flex row so the
  // toggle sits on the left and the action buttons hug the right edge.
  const showActionRow = canCollapse || !!actions;

  return (
    <>
      <motion.div
        initial={false}
        animate={{ height: showCollapsed ? heights.collapsed : heights.full }}
        transition={{ duration: 0.25, ease: [0.2, 0.65, 0.3, 0.9] }}
        style={{ overflow: 'hidden' }}
      >
        <div
          ref={innerRef}
          className="whitespace-pre-wrap break-words text-xs leading-relaxed text-foreground [overflow-wrap:anywhere]"
        >
          <MentionText text={text} fileRefs={fileRefs} projectRoot={projectRoot} />
        </div>
      </motion.div>
      <LooseFileRefs text={text} fileRefs={looseRefs ?? fileRefs} projectRoot={projectRoot} />
      {showActionRow && (
        <div className="mt-1 flex items-center justify-between gap-2">
          {canCollapse ? (
            <button
              type="button"
              onClick={() => setExpanded((e) => !e)}
              className="inline-flex items-center gap-1 text-xs font-medium text-muted-foreground hover:text-foreground"
            >
              <motion.span
                animate={{ rotate: expanded ? 180 : 0 }}
                transition={{ duration: 0.2 }}
                className="inline-flex"
              >
                <ChevronDown className="size-3" />
              </motion.span>
              {expanded ? 'Show less' : 'Show more'}
            </button>
          ) : (
            <span />
          )}
          {actions && (
            <div className="flex items-center gap-0.5">{actions}</div>
          )}
        </div>
      )}
    </>
  );
}

/** Hover action that deletes this user message and everything after it. */
function DeleteFromHereButton({ taskId, user }) {
  const deleteFromMessage = useAgent((s) => s.deleteFromMessage);
  return (
    <button
      type="button"
      onClick={() => deleteFromMessage(taskId, user)}
      aria-label="Delete this message and everything after it"
      title="Delete this message and everything after it"
      className="flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-muted hover:text-destructive"
    >
      <Trash2 className="size-3.5" />
    </button>
  );
}

// Copy-to-clipboard button shown on hover over a user message. Flips to a check
// icon for ~1.2s after a successful copy so the user gets feedback without a
// toast. Falls back to a textarea+execCommand path when the Clipboard API isn't
// available (older WebView2 builds, non-secure contexts).
function CopyButton({ text }) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef(null);

  const onCopy = async () => {
    if (!text) return;
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
      } else {
        const ta = document.createElement('textarea');
        ta.value = text;
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        document.execCommand('copy');
        document.body.removeChild(ta);
      }
      setCopied(true);
      if (timerRef.current) clearTimeout(timerRef.current);
      timerRef.current = setTimeout(() => setCopied(false), 1200);
    } catch {
      // swallow — copy is best-effort
    }
  };

  return (
    <button
      type="button"
      onClick={onCopy}
      aria-label={copied ? 'Copied' : 'Copy message'}
      title={copied ? 'Copied' : 'Copy message'}
      className="flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
    >
      {copied ? <Check className="size-3.5" /> : <Copy className="size-3.5" />}
    </button>
  );
}

// The agent appends an `[Attached images]\n- path\n- path…` footer to the
// backend message so the model sees both the inline image and its on-disk path.
// That footer is purely for the model — the chat UI already renders the image
// thumbnails above the bubble, so we strip it from the rendered text.
const ATTACHED_IMAGES_FOOTER_RE =
  /(?:\n\n)?\[Attached images\](?:\n[ \t]*-[^\n]*)+(?=\s*$|\n\n\[Referenced files)/;

function stripAttachedImagesFooter(text) {
  if (!text) return text;
  return text.replace(ATTACHED_IMAGES_FOOTER_RE, '');
}

/** Returns the image paths listed in a message's `[Attached images]` footer. */
function attachedImagePaths(message) {
  const raw = (message?.content || [])
    .filter((b) => b.type === 'text')
    .map((b) => b.text || '')
    .join('\n');
  const m = /\[Attached images\]((?:\n[ \t]*-[^\n]*)+)/.exec(raw);
  if (!m) return [];
  return m[1]
    .split('\n')
    .map((l) => l.replace(/^[ \t]*-[ \t]*/, '').trim())
    .filter(Boolean);
}

// Pull a plain-text representation out of a user message's content blocks so
// we can render it directly in the sticky header without re-using the full
// markdown renderer.
// Injected sub-agent escalation blocks (executor: "[Sub-agent 'X' escalated a
// question — …]\nQuestion: …") get a dedicated card instead of the plain user
// bubble.
const ESCALATION_PREFIX_RE = /^\[Sub-agent '([^']+)' escalated a question/;

function parseEscalation(text) {
  /** Extract {agentId, question} from an injected escalation block, or null. */
  const m = ESCALATION_PREFIX_RE.exec(text || '');
  if (!m) return null;
  const close = text.indexOf(']');
  let question = close >= 0 ? text.slice(close + 1).trim() : '';
  if (question.toLowerCase().startsWith('question:')) {
    question = question.slice('question:'.length).trim();
  }
  return { agentId: m[1], question };
}

function EscalationCard({ agentId, question, taskId }) {
  /** Dedicated chat card for a paused sub-agent's escalated question. */
  const openView = useAgent((s) => s.openSubagentView);
  const sub = useAgent((s) =>
    taskId ? s.subagentsByTask?.[taskId]?.[agentId] : null,
  );
  const name = sub?.name || agentId;
  return (
    <div className="rounded-md border border-warning/40 bg-warning/5 px-3 py-2 backdrop-blur-sm">
      <div className="mb-1.5 flex items-center gap-2">
        <HelpCircle className="size-3.5 shrink-0 text-warning" />
        <span className="text-[11px] font-medium uppercase tracking-wide text-warning">
          Sub-agent question
        </span>
        <button
          type="button"
          onClick={() => taskId && openView(taskId, agentId)}
          className="max-w-48 truncate rounded bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground transition-colors hover:text-foreground"
          title="Open the sub-agent's transcript"
        >
          {name}
        </button>
      </div>
      {question && <MarkdownBlock text={question} />}
      <p className="mt-1.5 text-[11px] italic leading-snug text-muted-foreground">
        The sub-agent is paused until this is answered — the orchestrator replies automatically.
      </p>
    </div>
  );
}

function userText(message) {
  if (!message) return '';
  const blocks = message.content || [];
  return stripAttachedImagesFooter(
    blocks
      .filter((b) => b.type === 'text')
      .map((b) => b.text || '')
      .join('\n'),
  ).trim();
}

// Machine-generated user messages (mode kickoffs, workflow/skill activations)
// render as a tag + the user's own prompt instead of pasting the full injected
// body into the chat. The complete text still goes to the model — this is
// purely a display treatment.
//
// `body` extracts the user-authored slice of the message; when it returns
// something, the message renders like any other user message (tag chip on top,
// prompt below, copy + timestamp actions) and the injected scaffolding is only
// revealed by clicking the tag. Capsules without a `body` (workflow / skill
// activations, which are entirely machine-written) keep the collapsed-capsule
// treatment.
const INJECTED_CAPSULES = [
  {
    prefix: 'GOAL MODE — ',
    label: 'Goal mode',
    body: (text) =>
      (text.match(/TRUE:\s*\n+([\s\S]*?)\n+\s*Rules while/) || [])[1]?.trim() || null,
  },
  { prefix: '### Activated workflow:', label: 'Workflow', body: () => null },
  { prefix: '### Activated skill:', label: 'Skill', body: () => null },
];

function matchInjectedCapsule(text) {
  if (!text) return null;
  const m = INJECTED_CAPSULES.find((c) => text.startsWith(c.prefix));
  return m ? { label: m.label, body: m.body(text) } : null;
}

// Message delivered by a concurrent agent task via `message_other_agent`. The
// backend stamps `PEER_MESSAGE_PREFIX` (rustic-agent task/peer_broker.rs) on the
// body — keep this prefix in sync with that constant.
const PEER_MESSAGE_PREFIX = 'PEER AGENT MESSAGE';
// Hub (all-projects agent) traffic — keep in sync with rustic-agent
// task/hub_broker.rs MANAGER_MESSAGE_PREFIX / HUB_CHILD_UPDATE_PREFIX.
const MANAGER_MESSAGE_PREFIX = 'MANAGER MESSAGE';
const HUB_CHILD_UPDATE_PREFIX = '[Child task update]';

function parsePeerMessage(text) {
  if (!text) return null;
  if (text.startsWith(HUB_CHILD_UPDATE_PREFIX)) {
    return {
      kind: 'Child tasks',
      title: 'Update from tasks you started',
      taskId: '',
      body: text.slice(HUB_CHILD_UPDATE_PREFIX.length).trim(),
    };
  }
  const manager = text.startsWith(MANAGER_MESSAGE_PREFIX);
  if (!manager && !text.startsWith(PEER_MESSAGE_PREFIX)) return null;
  const titleRe = manager ? /from the all-projects agent "([^"]*)"/ : /from concurrent task "([^"]*)"/;
  const title = (text.match(titleRe) || [])[1] || (manager ? 'All projects' : 'another task');
  const taskId = (text.match(/"[^"]*" \(([^)]*)\)/) || [])[1] || '';
  const split = text.indexOf('\n\n');
  const body = split === -1 ? '' : text.slice(split + 2).trim();
  return { kind: manager ? 'From All projects' : 'Peer agent', title, taskId, body };
}

// Peer messages are neither user input nor assistant output, so they get their
// own card: distinct tinted background plus the sending task's identity, so it
// is never mistaken for something the user typed.
function PeerMessageCard({ kind = 'Peer agent', title, taskId, body, actions }) {
  return (
    <div className="rounded-md border border-primary/30 bg-primary/5 px-3 py-2 backdrop-blur-sm">
      <div className="mb-1.5 flex items-center gap-2">
        <Users className="size-3.5 shrink-0 text-primary" />
        <span className="text-[10px] font-semibold uppercase tracking-wide text-primary">
          {kind}
        </span>
        <span className="min-w-0 flex-1 truncate text-xs text-muted-foreground" title={taskId}>
          {title}
        </span>
      </div>
      <CollapsibleUserText text={body} actions={actions} />
    </div>
  );
}

// Clickable tag chip (mirrors the image / skill / workflow tags used in the
// prompt box) that toggles the injected instructions the backend wrapped around
// the user's prompt.
function InjectedTag({ label, open, onToggle }) {
  return (
    <button
      type="button"
      onClick={onToggle}
      title={open ? 'Hide the injected instructions' : 'Show the injected instructions'}
      className="flex items-center gap-1 rounded bg-primary/10 px-1.5 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-primary transition-colors hover:bg-primary/20"
    >
      <Target className="size-3" />
      {label}
      <ChevronDown className={cn('size-3 transition-transform', open && 'rotate-180')} />
    </button>
  );
}

// Compact chip for an injected prompt: label + optional one-line preview,
// chevron expands to the full injected text for inspection.
function InjectedPromptCapsule({ label, preview, text }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="rounded-md border border-border/50 bg-muted/40">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="flex w-full items-center gap-2 px-3 py-1.5 text-left"
        title="Click to view the full injected prompt"
      >
        <span className="shrink-0 rounded bg-primary/10 px-1.5 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-primary">
          {label}
        </span>
        {preview && (
          <span className="min-w-0 flex-1 truncate text-xs text-muted-foreground">
            {preview}
          </span>
        )}
        <ChevronDown
          className={cn(
            'ml-auto size-3.5 shrink-0 text-muted-foreground transition-transform',
            open && 'rotate-180',
          )}
        />
      </button>
      {open && (
        <pre className="max-h-64 overflow-auto whitespace-pre-wrap border-t border-border/50 px-3 py-2 font-sans text-xs leading-relaxed text-muted-foreground">
          {text}
        </pre>
      )}
    </div>
  );
}

function ChatTurnInner({ turn, toolResults, taskId, projectRoot }) {
  const { user } = turn;
  const blocks = useMemo(() => coalesceTextBlocks(turn.blocks), [turn.blocks]);
  const chunks = useMemo(() => chunkBlocks(blocks), [blocks]);
  const { text: strippedText, paths: fileRefs0 } = stripFileRefsFooter(userText(user));
  const imageRefs = useMemo(() => {
    const fromAtt = (user?.attachments || []).map((a) => a?.relativePath || a?.path).filter(Boolean);
    return [...new Set([...attachedImagePaths(user), ...fromAtt])];
  }, [user]);
  const fileRefs = useMemo(
    () => (imageRefs.length ? [...fileRefs0, ...imageRefs] : fileRefs0),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [fileRefs0.join('\n'), imageRefs],
  );
  const text = strippedText.trim();
  const escalation = parseEscalation(text);
  const peerMessage = parsePeerMessage(text);
  const injectedCapsule = peerMessage ? null : matchInjectedCapsule(text);
  const attachments = user?.attachments || [];
  const userRelative = useRelativeTime(user?.timestamp);
  const [injectedOpen, setInjectedOpen] = useState(false);

  // Copy yields what the user actually typed, not the scaffolding wrapped
  // around it.
  const copyText = peerMessage?.body || injectedCapsule?.body || text;
  const userActions = text ? (
    <>
      {userRelative && (
        <span
          title={user?.timestamp ? new Date(user.timestamp).toLocaleString() : undefined}
          className="select-none text-[10px] tabular-nums text-muted-foreground"
        >
          {userRelative}
        </span>
      )}
      <CopyButton text={copyText} />
      {user && <DeleteFromHereButton taskId={taskId} user={user} />}
    </>
  ) : null;

  return (
    <div className="flex flex-col">
      {user && (
        // Sticky user message. As the user scrolls down through the assistant
        // output for this turn, this header pins to the top of the scroll
        // viewport. When the next turn comes into view, its own sticky header
        // pushes this one out.
        <div className="sticky top-0 z-20">
          <div className="mx-auto w-full max-w-3xl px-3 pt-2">
            {escalation ? (
              <EscalationCard
                agentId={escalation.agentId}
                question={escalation.question}
                taskId={taskId}
              />
            ) : peerMessage ? (
              <PeerMessageCard
                kind={peerMessage.kind}
                title={peerMessage.title}
                taskId={peerMessage.taskId}
                body={peerMessage.body}
                actions={userActions}
              />
            ) : (
            <div data-ink-frame="card" className="rounded-md border border-border/50 bg-muted/60 px-3 py-2 backdrop-blur-sm">
              {attachments.length > 0 && (
                <div className={cn('flex flex-wrap gap-2', text && 'mb-2')}>
                  {attachments.map((att, idx) => (
                    <SentAttachmentChip
                      key={`att-${idx}`}
                      attachment={att}
                      src={att.url || att.src}
                      name={att.name}
                    />
                  ))}
                </div>
              )}
              {text && injectedCapsule?.body ? (
                <div className="flex flex-col gap-1.5">
                  <div className="flex items-center">
                    <InjectedTag
                      label={injectedCapsule.label}
                      open={injectedOpen}
                      onToggle={() => setInjectedOpen((v) => !v)}
                    />
                  </div>
                  {injectedOpen && (
                    <pre className="max-h-64 overflow-auto whitespace-pre-wrap rounded-md border border-border/50 bg-background/40 px-2 py-1.5 font-sans text-[11px] leading-relaxed text-muted-foreground">
                      {text}
                    </pre>
                  )}
                  <CollapsibleUserText text={injectedCapsule.body} actions={userActions} />
                </div>
              ) : text && injectedCapsule ? (
                <InjectedPromptCapsule label={injectedCapsule.label} text={text} />
              ) : text ? (
                <CollapsibleUserText
                  text={text}
                  actions={userActions}
                  fileRefs={fileRefs}
                  looseRefs={fileRefs0}
                  projectRoot={projectRoot}
                />
              ) : null}
            </div>
            )}
          </div>
        </div>
      )}

      {blocks.length > 0 && (
        <div className="mx-auto w-full max-w-3xl px-3 py-3">
          {/*
            Plan-style container: a continuous vertical dashed line connects
            every assistant block (thinking, text, tool_use) for this turn.
            Block rows position their status icon on the line and use a
            background-colored wrapper to "punch through" it, mimicking the
            agent-plan reference. Text blocks have no icon and just sit
            indented in the column to the right of the line.
          */}
          <div className="relative">
            <div className="pointer-events-none absolute bottom-2 left-[9px] top-2 border-l-2 border-dashed border-muted-foreground/25" />
            <div className="space-y-1">
              {chunks
                ? chunks.map((chunk, ci) => (
                    <BlockChunk
                      key={`chunk-${ci}`}
                      items={chunk}
                      offset={ci * CHUNK_BLOCKS}
                      isTail={ci === chunks.length - 1}
                      eager={ci === 0 || ci === chunks.length - 1}
                      heightKey={`${taskId}:${blocks[0]?.messageId}:${ci}`}
                      toolResults={toolResults}
                    />
                  ))
                : blocks.map((entry, idx) => (
                    <TurnBlock
                      key={`${entry.messageId}-${idx}`}
                      entry={entry}
                      isLast={idx === blocks.length - 1}
                      result={entry.block.type === 'tool_use' ? toolResults?.[entry.block.id] : undefined}
                    />
                  ))}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

/** An ask_user call: its tool row (stopped once the run is gone unanswered) plus the transcript card. */
function AskUserToolRow({ block, result, timestamp, messageId }) {
  const running = useAgent((s) => s._isTaskRunning(s.activeTaskId));
  const hasResult = result?.output !== undefined && result?.output !== null;
  return (
    <>
      <ToolCallCard
        name={block.name}
        input={block.input}
        output={result?.output}
        isError={result?.is_error}
        interrupted={!!block.interrupted || (!hasResult && !running)}
        timestamp={timestamp}
      />
      <AskUserFromTranscript
        messageId={messageId}
        input={block.input}
        output={result?.output}
        isError={result?.is_error}
        interrupted={!!block.interrupted}
      />
    </>
  );
}

/** One assistant block of a turn: text, thinking, tool call, image or question. */
function TurnBlock({ entry, isLast, result }) {
  const { block, streaming, timestamp } = entry;
  if (block.type === 'text') {
    return <AssistantTextBlock block={block} isStreamingBlock={streaming && isLast} />;
  }
  if (block.type === 'thinking') {
    return (
      <ThinkingRow
        block={block}
        text={block.text}
        done={!!block.done}
        interrupted={!!block.interrupted}
        durationSecs={block.durationSecs}
      />
    );
  }
  if (block.type === 'tool_use' && block.name === 'ask_user') {
    return <AskUserToolRow block={block} result={result} timestamp={timestamp} messageId={entry.messageId} />;
  }
  if (block.type === 'tool_use') {
    return (
      <ToolCallCard
        name={block.name}
        input={block.input}
        output={result?.output}
        isError={result?.is_error}
        interrupted={!!block.interrupted}
        truncated={result?.truncated}
        truncatedTaskId={result?.truncatedTaskId}
        truncatedSortOrder={result?.truncatedSortOrder}
        blockIndex={result?.blockIndex}
        timestamp={timestamp}
      />
    );
  }
  if (block.type === 'image') {
    return (
      <div className="pl-7">
        <ImageAttachment src={block.source?.url || block.url} galleryRef={block} />
      </div>
    );
  }
  if (block.type === 'ask_user') {
    return (
      <AskUserInline
        requestId={block.request_id}
        questions={block.questions}
        answered={!!block.answered}
        answers={block.answers}
        cancelled={!!block.cancelled}
        interrupted={!!block.interrupted}
      />
    );
  }
  return null;
}

// A turn can hold hundreds of tool calls. The transcript virtualises whole
// turns, so such a turn used to mount every card at once. Past
// WINDOW_MIN_BLOCKS a turn's blocks are grouped into chunks, and a chunk far
// from the viewport is replaced by an empty box of the same height. The turn
// keeps its single container, which the sticky user header and the connecting
// line both depend on.
const CHUNK_BLOCKS = 24;
const WINDOW_MIN_BLOCKS = CHUNK_BLOCKS * 2;
/** How far outside the viewport a chunk stays mounted. */
const WINDOW_MARGIN_PX = 1200;

// Last measured height per chunk, so a turn that scrolls back into the
// transcript lays out at its real size instead of an estimate.
const CHUNK_HEIGHTS = new Map();
const CHUNK_HEIGHTS_MAX = 4000;

/** Remember a chunk's height, dropping the oldest entry at the cap. */
function rememberChunkHeight(key, height) {
  CHUNK_HEIGHTS.delete(key);
  if (CHUNK_HEIGHTS.size >= CHUNK_HEIGHTS_MAX) {
    CHUNK_HEIGHTS.delete(CHUNK_HEIGHTS.keys().next().value);
  }
  CHUNK_HEIGHTS.set(key, height);
}

/** Rough height of a chunk that has never been rendered. */
function estimateChunkHeight(items) {
  let height = 0;
  for (const { block } of items) {
    if (block.type === 'text') {
      height += Math.min(800, 28 + Math.ceil((block.text?.length || 0) / 80) * 18);
    } else if (block.type === 'image') {
      height += 200;
    } else {
      height += 30;
    }
    height += 4;
  }
  return height;
}

/** Split a turn's blocks into chunks, or `null` when the turn is short enough to render whole. */
function chunkBlocks(blocks) {
  if (blocks.length <= WINDOW_MIN_BLOCKS) return null;
  const chunks = [];
  for (let i = 0; i < blocks.length; i += CHUNK_BLOCKS) chunks.push(blocks.slice(i, i + CHUNK_BLOCKS));
  return chunks;
}

/**
 * The scroll container a turn is listed in (`scrollRef`) and the list's
 * pinned-to-bottom flag (`stickRef`). Absent outside a virtual list; turns
 * then render every block.
 */
export const TurnScrollContext = React.createContext(null);

/** Marks a chunk element, so the list can tell a windowed turn from a plain one. */
export const TURN_CHUNK_ATTR = 'data-turn-chunk';

function BlockChunkInner({ items, offset, isTail, eager, heightKey, toolResults }) {
  const scroll = React.useContext(TurnScrollContext);
  const ref = useRef(null);
  const [near, setNear] = useState(false);
  // Anything that goes wrong finding the scroll container shows the blocks.
  const [failOpen, setFailOpen] = useState(false);
  const shown = eager || near || failOpen || !scroll;
  const knownHeight = useRef(CHUNK_HEIGHTS.get(heightKey) ?? null);
  // Height at the last measurement, to tell how much a change added or removed.
  const lastHeight = useRef(null);

  // Decide before the first paint when the scroll container is already known.
  useLayoutEffect(() => {
    const el = ref.current;
    const root = scroll?.scrollRef?.current;
    if (!el || !root) return;
    const box = el.getBoundingClientRect();
    const view = root.getBoundingClientRect();
    if (box.bottom >= view.top - WINDOW_MARGIN_PX && box.top <= view.bottom + WINDOW_MARGIN_PX) {
      setNear(true);
    }
  }, [scroll]);

  useEffect(() => {
    if (!scroll) return undefined;
    const el = ref.current;
    const root = scroll.scrollRef?.current;
    if (!el || !root || typeof IntersectionObserver === 'undefined') {
      setFailOpen(true);
      return undefined;
    }
    const observer = new IntersectionObserver(
      (entries) => setNear(entries[entries.length - 1].isIntersecting),
      { root, rootMargin: `${WINDOW_MARGIN_PX}px 0px` },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, [scroll]);

  // Keep what the user is looking at in place. The list does not correct the
  // scroll offset for a windowed turn (it cannot tell where inside the turn a
  // change happened), so each chunk does: a chunk that lies entirely above
  // the viewport and changes height moves everything on screen by that much.
  // A change at or below the top of the viewport needs no correction.
  const measure = React.useCallback(() => {
    const el = ref.current;
    if (!el) return;
    const height = el.offsetHeight;
    const previous = lastHeight.current;
    lastHeight.current = height;
    if (previous === null || previous === height) return;
    const root = scroll?.scrollRef?.current;
    if (!root || scroll.stickRef?.current) return;
    const wasBottom = el.getBoundingClientRect().top + previous;
    if (wasBottom <= root.getBoundingClientRect().top) root.scrollTop += height - previous;
  }, [scroll]);

  // Runs before paint when the chunk swaps between placeholder and content.
  useLayoutEffect(measure, [shown, measure]);

  // Track the real height while mounted: cards settle and expand after mount.
  useEffect(() => {
    const el = ref.current;
    if (!shown || !el || typeof ResizeObserver === 'undefined') return undefined;
    const record = () => {
      measure();
      knownHeight.current = el.offsetHeight;
      rememberChunkHeight(heightKey, el.offsetHeight);
    };
    record();
    const observer = new ResizeObserver(record);
    observer.observe(el);
    return () => observer.disconnect();
  }, [shown, heightKey, measure]);

  const marker = { [TURN_CHUNK_ATTR]: '' };
  if (!shown) {
    return (
      <div
        ref={ref}
        {...marker}
        aria-hidden
        style={{ height: knownHeight.current ?? estimateChunkHeight(items) }}
      />
    );
  }
  return (
    <div ref={ref} {...marker} className="space-y-1">
      {items.map((entry, i) => (
        <TurnBlock
          key={`${entry.messageId}-${offset + i}`}
          entry={entry}
          isLast={isTail && i === items.length - 1}
          result={entry.block.type === 'tool_use' ? toolResults?.[entry.block.id] : undefined}
        />
      ))}
    </div>
  );
}

/** True when two block entries render the same, given their tool results. */
function blockEntryEqual(x, y, prevResults, nextResults) {
  if (
    x.block !== y.block ||
    x.streaming !== y.streaming ||
    x.messageId !== y.messageId ||
    x.timestamp !== y.timestamp
  ) {
    return false;
  }
  return (
    y.block.type !== 'tool_use' ||
    toolResultEqual(prevResults?.[y.block.id], nextResults?.[y.block.id])
  );
}

/** Lets settled chunks skip the re-render every streaming flush would otherwise cause. */
function blockChunkPropsEqual(prev, next) {
  if (
    prev.offset !== next.offset ||
    prev.isTail !== next.isTail ||
    prev.eager !== next.eager ||
    prev.heightKey !== next.heightKey ||
    prev.items.length !== next.items.length
  ) {
    return false;
  }
  for (let i = 0; i < next.items.length; i++) {
    if (!blockEntryEqual(prev.items[i], next.items[i], prev.toolResults, next.toolResults)) return false;
  }
  return true;
}

const BlockChunk = React.memo(BlockChunkInner, blockChunkPropsEqual);

/** Reference equality for the {output, is_error} entries groupToolResults rebuilds each pass. */
function toolResultEqual(a, b) {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.output === b.output && a.is_error === b.is_error;
}

/** Skips re-rendering settled turns: the store updates immutably, so unchanged turns keep the same user/block references. */
function chatTurnPropsEqual(prev, next) {
  if (prev.taskId !== next.taskId || prev.projectRoot !== next.projectRoot) return false;
  const a = prev.turn;
  const b = next.turn;
  if (a !== b) {
    if (a.user !== b.user || a.blocks.length !== b.blocks.length) return false;
  }
  for (let i = 0; i < b.blocks.length; i++) {
    if (!blockEntryEqual(a.blocks[i], b.blocks[i], prev.toolResults, next.toolResults)) return false;
  }
  return true;
}

export const ChatTurn = React.memo(ChatTurnInner, chatTurnPropsEqual);

export default ChatTurn;
