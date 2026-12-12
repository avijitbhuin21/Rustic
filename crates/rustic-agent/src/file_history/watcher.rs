//! Project-scoped filesystem watcher.
//!
//! Wraps `notify-debouncer-full` to feed `DirtyPathAccumulator` with the
//! paths that actually changed since the last snapshot. The sweep worker
//! then drains the accumulator and calls `shadow.track_paths` (targeted)
//! instead of `shadow.track` (full walk), per the design in
//! [docs/educated-guesses/005-notify-integration-design.md](../../../../docs/educated-guesses/005-notify-integration-design.md).
//!
//! One watcher per project. The watcher is created when the project's
//! `FileHistoryHandle` is built and dropped when the project closes;
//! `notify-debouncer-full` cleans up its OS-level handles on drop.
//!
//! ### Lost events
//! The kernel's notify buffer can overflow under heavy write load (e.g.
//! `cargo build` writing thousands of artifacts). When the debouncer
//! reports errors, we set `DirtyPathAccumulator::mark_lost` so the next
//! sweep falls back to a full walk — the correctness backstop.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use notify::{EventHandler, EventKind, RecursiveMode};
use notify_debouncer_full::{new_debouncer_opt, DebounceEventResult, Debouncer};

use super::accumulator::DirtyPathAccumulator;
use super::walk::HARD_DENY_DIRS;

/// Default debounce window: long enough to coalesce editor save bursts
/// (3-5 events in ~50 ms), short enough that the changed-files panel
/// stays responsive.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(100);

thread_local! {
    static HANDOFF: RefCell<Option<Box<dyn EventHandler>>> = const { RefCell::new(None) };
}

/// No-op `notify::Watcher`: the host owns the single OS watch per project and
/// pushes raw events in, so the debouncer's input handler is captured here
/// (it is constructed synchronously on the calling thread) instead of being
/// wired to a second OS-level watcher.
struct ExternalWatcher;

impl notify::Watcher for ExternalWatcher {
    fn new<F: EventHandler>(event_handler: F, _config: notify::Config) -> notify::Result<Self> {
        HANDOFF.with(|h| *h.borrow_mut() = Some(Box::new(event_handler)));
        Ok(Self)
    }

    fn watch(&mut self, _path: &Path, _recursive_mode: RecursiveMode) -> notify::Result<()> {
        Ok(())
    }

    fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
        Ok(())
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

/// File-ID cache for the debouncer's rename pairing. Same as the stock
/// `FileIdMap` except that it never records paths under [`HARD_DENY_DIRS`]:
/// events there are dropped by `process_event` anyway, and on a real project
/// those directories (`target`, `node_modules`) hold nine tenths of the
/// entries, at roughly 300 bytes each.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[derive(Default)]
struct FilteredFileIdCache {
    paths: std::collections::HashMap<PathBuf, notify_debouncer_full::file_id::FileId>,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl notify_debouncer_full::FileIdCache for FilteredFileIdCache {
    fn cached_file_id(
        &self,
        path: &Path,
    ) -> Option<impl AsRef<notify_debouncer_full::file_id::FileId>> {
        self.paths.get(path)
    }

    fn add_path(&mut self, path: &Path, recursive_mode: RecursiveMode) {
        if path_is_in_hard_denied(path) {
            return;
        }
        let max_depth = (recursive_mode != RecursiveMode::Recursive).then_some(1);
        let walk = ignore::WalkBuilder::new(path)
            .standard_filters(false)
            .follow_links(true)
            .max_depth(max_depth)
            .filter_entry(|e| {
                e.depth() == 0
                    || !e
                        .file_name()
                        .to_str()
                        .is_some_and(|n| HARD_DENY_DIRS.contains(&n))
            })
            .build();
        for entry in walk.flatten() {
            let path = entry.into_path();
            if let Ok(id) = notify_debouncer_full::file_id::get_file_id(&path) {
                self.paths.insert(path, id);
            }
        }
    }

    fn remove_path(&mut self, path: &Path) {
        self.paths.retain(|p, _| !p.starts_with(path));
    }
}

// Linux reports rename cookies, so the debouncer needs no file-ID cache there.
#[cfg(any(target_os = "linux", target_os = "android"))]
type WatchCache = notify_debouncer_full::NoCache;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
type WatchCache = FilteredFileIdCache;

struct FeedInner {
    input: Mutex<Box<dyn EventHandler>>,
    project_root: PathBuf,
}

/// Owning handle for one project's file-history event pipeline. Drop to stop.
pub struct FileWatcher {
    _debouncer: Debouncer<ExternalWatcher, WatchCache>,
    _feed: Arc<FeedInner>,
    project_root: PathBuf,
}

/// Weak sender of raw OS events into a [`FileWatcher`]'s debouncer.
#[derive(Clone)]
pub struct FileWatcherFeed {
    inner: Weak<FeedInner>,
}

impl FileWatcher {
    /// Build the debounced pipeline for `project_root` without an OS watch; raw events arrive through the returned feed.
    pub fn attach(
        project_root: PathBuf,
        accumulator: Arc<DirtyPathAccumulator>,
    ) -> Result<(Self, FileWatcherFeed), FileWatcherError> {
        let acc_for_cb = Arc::clone(&accumulator);
        HANDOFF.with(|h| h.borrow_mut().take());
        let mut debouncer = new_debouncer_opt::<_, ExternalWatcher, WatchCache>(
            DEFAULT_DEBOUNCE,
            None,
            move |result: DebounceEventResult| {
                handle_events(&acc_for_cb, result);
            },
            WatchCache::default(),
            notify::Config::default(),
        )
        .map_err(FileWatcherError::Notify)?;
        let input = HANDOFF.with(|h| h.borrow_mut().take()).ok_or_else(|| {
            FileWatcherError::Notify(notify::Error::generic("debouncer handler not captured"))
        })?;

        // Registers the root with the file-id cache (rename pairing); the
        // watcher half is a no-op.
        debouncer
            .watch(&project_root, RecursiveMode::Recursive)
            .map_err(FileWatcherError::Notify)?;

        let feed = Arc::new(FeedInner {
            input: Mutex::new(input),
            project_root: project_root.clone(),
        });
        let handle = FileWatcherFeed {
            inner: Arc::downgrade(&feed),
        };
        Ok((
            Self {
                _debouncer: debouncer,
                _feed: feed,
                project_root,
            },
            handle,
        ))
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }
}

impl FileWatcherFeed {
    /// True while the owning `FileWatcher` is still alive.
    pub fn is_alive(&self) -> bool {
        self.inner.strong_count() > 0
    }
    /// Forward one raw event observed by a watch on `watch_root`; returns false once the owning `FileWatcher` is dropped.
    pub fn feed(&self, watch_root: &Path, event: &notify::Result<notify::Event>) -> bool {
        let Some(inner) = self.inner.upgrade() else {
            return false;
        };
        let forwarded = match event {
            Ok(ev) => {
                let mut ev = ev.clone();
                for p in ev.paths.iter_mut() {
                    *p = rebase(p, watch_root, &inner.project_root);
                }
                Ok(ev)
            }
            Err(e) => Err(notify::Error::generic(&e.to_string()).set_paths(e.paths.clone())),
        };
        if let Ok(mut input) = inner.input.lock() {
            input.handle_event(forwarded);
        }
        true
    }
}

/// Re-root `p` from the host watch path onto the accumulator's project root (they differ by canonicalization, e.g. `\\?\`).
fn rebase(p: &Path, watch_root: &Path, project_root: &Path) -> PathBuf {
    if p.starts_with(project_root) {
        return p.to_path_buf();
    }
    match p.strip_prefix(watch_root) {
        Ok(rel) if rel.as_os_str().is_empty() => project_root.to_path_buf(),
        Ok(rel) => project_root.join(rel),
        Err(_) => p.to_path_buf(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FileWatcherError {
    #[error("notify: {0}")]
    Notify(notify::Error),
}

/// Single entry point that routes both the success and failure paths into
/// the accumulator. Lives outside the closure so it can be tested with
/// synthetic event vectors.
fn handle_events(accumulator: &DirtyPathAccumulator, result: DebounceEventResult) {
    match result {
        Ok(events) => {
            for ev in events {
                process_event(accumulator, &ev.event);
            }
        }
        Err(errors) => {
            for e in &errors {
                tracing::warn!(?e, "fs watcher dropped events");
            }
            // Sticky until the next drain — see DirtyPathAccumulator::mark_lost.
            accumulator.mark_lost();
        }
    }
}

/// Translate one notify Event into accumulator calls. Filters out paths
/// that fall under [`HARD_DENY_DIRS`] (no point recording dirty paths the
/// sweep walker would skip anyway) and ignores access-only events.
fn process_event(accumulator: &DirtyPathAccumulator, event: &notify::Event) {
    use notify::event::{ModifyKind, RenameMode};

    if event.need_rescan() {
        // Backend explicitly told us a rescan is required (typically a
        // dropped-events / overflow signal). Mark lost — the next sweep
        // will do a full walk anyway.
        accumulator.mark_lost();
        return;
    }

    // Skip access events (Open/Read/etc.) — they don't change anything.
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }

    // Skip paths under hard-denied directories. Same list the walker uses
    // so file_history sweeps never see them either.
    let any_in_denied = event.paths.iter().any(|p| path_is_in_hard_denied(p));
    if any_in_denied {
        return;
    }

    match &event.kind {
        EventKind::Create(_)
        | EventKind::Modify(ModifyKind::Data(_))
        | EventKind::Modify(ModifyKind::Any)
        | EventKind::Modify(ModifyKind::Other)
        | EventKind::Modify(ModifyKind::Metadata(_)) => {
            for p in &event.paths {
                accumulator.record_modified(p);
            }
        }
        EventKind::Modify(ModifyKind::Name(rename_mode)) => match rename_mode {
            RenameMode::Both => {
                // notify pairs From/To into one event with two paths when
                // it can match them via inode tracking.
                if event.paths.len() == 2 {
                    accumulator.record_rename(&event.paths[0], &event.paths[1]);
                } else {
                    // Defensive: rare backend quirk. Treat every path as
                    // modified — track_paths will reconcile against disk.
                    for p in &event.paths {
                        accumulator.record_modified(p);
                    }
                }
            }
            RenameMode::From => {
                // The "from" half of an unmatched rename — file went away
                // from this path. The matching To, if it ever lands, will
                // arrive as a separate Create event.
                for p in &event.paths {
                    accumulator.record_removed(p);
                }
            }
            RenameMode::To | RenameMode::Any | RenameMode::Other => {
                for p in &event.paths {
                    accumulator.record_modified(p);
                }
            }
        },
        EventKind::Remove(_) => {
            for p in &event.paths {
                accumulator.record_removed(p);
            }
        }
        EventKind::Any | EventKind::Other => {
            // Backend couldn't classify the change. Conservative: treat as
            // modification so the next sweep re-reads the path. The
            // shadow.track_paths code handles "file doesn't exist anymore"
            // by removing it from the tree.
            for p in &event.paths {
                accumulator.record_modified(p);
            }
        }
        EventKind::Access(_) => unreachable!("filtered above"),
    }
}

/// True when any path component matches one of the hard-denied directory
/// names. Component-level match — `/foo/node_modules/bar/baz.js` is denied
/// but `/foo/node_modules_lookalike/x.js` is not.
fn path_is_in_hard_denied(p: &Path) -> bool {
    p.components().any(|c| {
        if let std::path::Component::Normal(name) = c {
            if let Some(s) = name.to_str() {
                return HARD_DENY_DIRS.contains(&s);
            }
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[cfg(unix)]
    const ROOT: &str = "/tmp/proj";
    #[cfg(windows)]
    const ROOT: &str = "C:\\tmp\\proj";

    fn rel(p: &str) -> PathBuf {
        let mut path = PathBuf::from(ROOT);
        for part in p.split('/') {
            path.push(part);
        }
        path
    }

    fn make_acc() -> Arc<DirtyPathAccumulator> {
        let a = Arc::new(DirtyPathAccumulator::new(PathBuf::from(ROOT)));
        a.set_active("t", "m");
        a
    }

    fn event(kind: EventKind, paths: Vec<PathBuf>) -> notify::Event {
        notify::Event {
            kind,
            paths,
            attrs: Default::default(),
        }
    }

    #[test]
    fn create_event_records_as_modified() {
        let acc = make_acc();
        process_event(
            &acc,
            &event(
                EventKind::Create(notify::event::CreateKind::File),
                vec![rel("src/foo.rs")],
            ),
        );
        let set = acc.peek_active().unwrap();
        assert!(set.modified.contains("src/foo.rs"));
    }

    #[test]
    fn modify_data_event_records_as_modified() {
        let acc = make_acc();
        process_event(
            &acc,
            &event(
                EventKind::Modify(notify::event::ModifyKind::Data(
                    notify::event::DataChange::Content,
                )),
                vec![rel("file.rs")],
            ),
        );
        let set = acc.peek_active().unwrap();
        assert!(set.modified.contains("file.rs"));
    }

    #[test]
    fn remove_event_records_as_removed() {
        let acc = make_acc();
        process_event(
            &acc,
            &event(
                EventKind::Remove(notify::event::RemoveKind::File),
                vec![rel("doomed.rs")],
            ),
        );
        let set = acc.peek_active().unwrap();
        assert!(set.removed.contains("doomed.rs"));
    }

    #[test]
    fn rename_both_with_two_paths_records_rename() {
        let acc = make_acc();
        process_event(
            &acc,
            &event(
                EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Both,
                )),
                vec![rel("old.rs"), rel("new.rs")],
            ),
        );
        let set = acc.peek_active().unwrap();
        assert!(set.removed.contains("old.rs"));
        assert!(set.modified.contains("new.rs"));
    }

    #[test]
    fn access_events_ignored() {
        let acc = make_acc();
        process_event(
            &acc,
            &event(
                EventKind::Access(notify::event::AccessKind::Read),
                vec![rel("read.rs")],
            ),
        );
        let set = acc.peek_active().unwrap();
        assert!(set.is_empty());
    }

    #[test]
    fn paths_in_hard_denied_dirs_filtered() {
        let acc = make_acc();
        for denied in &["node_modules", "target", ".git", "dist"] {
            let path = rel(&format!("{}/inner.rs", denied));
            process_event(
                &acc,
                &event(
                    EventKind::Create(notify::event::CreateKind::File),
                    vec![path],
                ),
            );
        }
        let set = acc.peek_active().unwrap();
        assert!(
            set.is_empty(),
            "denied dirs should never enter the dirty set"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn file_id_cache_skips_hard_denied_dirs() {
        use notify_debouncer_full::FileIdCache;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(root.join("src/target")).unwrap();
        std::fs::write(root.join("src/deep/a.rs"), "a").unwrap();
        std::fs::write(root.join("node_modules/pkg/i.js"), "i").unwrap();
        std::fs::write(root.join("src/target/o.bin"), "o").unwrap();

        let mut cache = FilteredFileIdCache::default();
        cache.add_path(&root, RecursiveMode::Recursive);
        assert!(cache.cached_file_id(&root.join("src/deep/a.rs")).is_some());
        assert!(cache.cached_file_id(&root.join("src/deep")).is_some());
        assert!(cache.cached_file_id(&root.join("node_modules")).is_none());
        assert!(cache
            .cached_file_id(&root.join("node_modules/pkg/i.js"))
            .is_none());
        assert!(cache
            .cached_file_id(&root.join("src/target/o.bin"))
            .is_none());

        // A denied path handed in directly (a create event) is not recorded either.
        cache.add_path(
            &root.join("node_modules/pkg/i.js"),
            RecursiveMode::Recursive,
        );
        assert!(cache
            .cached_file_id(&root.join("node_modules/pkg/i.js"))
            .is_none());

        cache.remove_path(&root.join("src/deep"));
        assert!(cache.cached_file_id(&root.join("src/deep/a.rs")).is_none());
    }

    // The debouncer must still pair a cookie-less rename (what macOS FSEvents
    // delivers) into one from→to event for a tracked file.
    #[cfg(target_os = "macos")]
    #[test]
    fn cookieless_rename_is_still_paired_through_the_feed() {
        use notify::event::{ModifyKind, RenameMode};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let from = root.join("src/old.rs");
        let to = root.join("src/new.rs");
        std::fs::write(&from, "x").unwrap();

        let acc = Arc::new(DirtyPathAccumulator::new(root.clone()));
        acc.set_active("t", "m");
        let (_watcher, feed) = FileWatcher::attach(root.clone(), Arc::clone(&acc)).unwrap();

        std::fs::rename(&from, &to).unwrap();
        let any = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
        assert!(feed.feed(&root, &Ok(event(any, vec![from]))));
        assert!(feed.feed(&root, &Ok(event(any, vec![to]))));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let set = acc.peek_active().unwrap();
            if set.removed.contains("src/old.rs") && set.modified.contains("src/new.rs") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rename not delivered: {set:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn need_rescan_marks_lost() {
        let acc = make_acc();
        // notify::Event::need_rescan() returns true when the flag is set.
        let mut ev = event(EventKind::Other, vec![rel("anywhere.rs")]);
        ev.attrs.set_flag(notify::event::Flag::Rescan);
        process_event(&acc, &ev);
        let set = acc.peek_active().unwrap();
        assert!(set.lost);
    }

    #[test]
    fn handle_events_marks_lost_on_err_result() {
        let acc = make_acc();
        // Construct a minimal DebounceEventResult Err. notify::Error has
        // helper constructors for common cases.
        let errs: Vec<notify::Error> = vec![notify::Error::generic("simulated buffer overflow")];
        handle_events(&acc, Err(errs));
        let set = acc.peek_active().unwrap();
        assert!(set.lost);
    }
}
