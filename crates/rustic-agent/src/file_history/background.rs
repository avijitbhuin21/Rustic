//! Crediting writes a backgrounded `run_command` makes after its 25 s hand-off.
//!
//! At hand-off `run_command` opens a window for the terminal session. When the
//! command later exits on its own back to the prompt, the host calls
//! [`on_command_finished`] and the window's writes are swept and credited to the
//! task. The window is dropped without crediting when the terminal closes or is
//! killed, when it is older than [`WINDOW_CAP`], or when the task's next command
//! checkpoints. A never-ending process (dev server) therefore never credits.
//! Paths the user saved, or another task's edit tool wrote, while the window was
//! open are never credited.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use super::sweep::{SweepJob, SweepWorker};
use super::tracker::FileHistory;

/// Oldest window that can still be credited.
pub const WINDOW_CAP: Duration = Duration::from_secs(30 * 60);

struct Window {
    history: FileHistory,
    worker: Arc<SweepWorker>,
    task_id: String,
    message_id: String,
    opened_at: Instant,
    /// Paths someone else wrote while the window was open.
    excluded: HashSet<String>,
}

/// Terminal session id → open window.
fn windows() -> MutexGuard<'static, HashMap<u64, Window>> {
    static W: OnceLock<Mutex<HashMap<u64, Window>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Open a window for a command handed off to the background in `session_id`.
pub fn open_window(
    session_id: u64,
    history: FileHistory,
    worker: Arc<SweepWorker>,
    task_id: &str,
    message_id: &str,
) {
    open_window_at(
        session_id,
        history,
        worker,
        task_id,
        message_id,
        Instant::now(),
    );
}

/// `open_window` with an explicit open time (tests backdate it to hit the cap).
pub(crate) fn open_window_at(
    session_id: u64,
    history: FileHistory,
    worker: Arc<SweepWorker>,
    task_id: &str,
    message_id: &str,
    opened_at: Instant,
) {
    let mut map = windows();
    map.retain(|_, w| w.opened_at.elapsed() < WINDOW_CAP);
    map.insert(
        session_id,
        Window {
            history,
            worker,
            task_id: task_id.to_string(),
            message_id: message_id.to_string(),
            opened_at,
            excluded: HashSet::new(),
        },
    );
}

/// The command in `session_id` exited on its own: credit what it wrote since the hand-off. Returns whether a sweep was queued.
pub fn on_command_finished(session_id: u64) -> bool {
    let Some(w) = windows().remove(&session_id) else {
        return false;
    };
    if w.opened_at.elapsed() >= WINDOW_CAP {
        return false;
    }
    let excluded: Vec<String> = w.excluded.into_iter().collect();
    w.history.mark_foreign_for_task(&w.task_id, &excluded);
    w.worker
        .enqueue(SweepJob {
            task_id: w.task_id,
            message_id: w.message_id,
            bash_start: SystemTime::now(),
        })
        .is_ok()
}

/// The session closed or was killed: drop its window without crediting.
pub fn on_session_closed(session_id: u64) {
    windows().remove(&session_id);
}

/// Drop `task_id`'s windows on `history` (its next command starts a new window).
pub(crate) fn drop_for_task(history: &FileHistory, task_id: &str) {
    windows().retain(|_, w| !(w.task_id == task_id && w.history.same_as(history)));
}

/// Record that `writer` (a task id, or `"__user__"`) wrote `rel_path` on `history`.
pub(crate) fn note_write(history: &FileHistory, writer: &str, rel_path: &str) {
    for w in windows().values_mut() {
        if w.task_id != writer && w.history.same_as(history) {
            w.excluded.insert(rel_path.to_string());
        }
    }
}

/// Whether `session_id` has an open window (tests).
#[cfg(test)]
pub(crate) fn has_window(session_id: u64) -> bool {
    windows().contains_key(&session_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_history::sweep::ChangeCallback;
    use rustic_db::Database;
    use std::path::PathBuf;

    type Collected = Arc<Mutex<Vec<String>>>;

    struct Fx {
        _dirs: (tempfile::TempDir, tempfile::TempDir),
        history: FileHistory,
        worker: Arc<SweepWorker>,
        root: PathBuf,
        got: Collected,
    }

    /// History + sweep worker for task `t`, snapshot `m` opened, hand-off sweep done.
    fn fx() -> Fx {
        let cfg = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("seed.txt"), "s").unwrap();
        let db = Arc::new(Mutex::new(Database::in_memory().unwrap()));
        {
            let g = db.lock().unwrap();
            g.conn()
                .execute(
                    "INSERT INTO projects (id, name, root_path) VALUES ('p','p','p')",
                    [],
                )
                .unwrap();
            g.conn()
                .execute(
                    "INSERT INTO tasks (id, project_id, title, status, provider_type, model)
                     VALUES ('t','p','t','created','native','m')",
                    [],
                )
                .unwrap();
        }
        let history = FileHistory::new(db, root.clone(), cfg.path()).unwrap();
        history.open_snapshot("m", "t").unwrap();
        history.record_post_bash_state("m").unwrap();
        let got: Collected = Arc::default();
        let sink = got.clone();
        let cb: ChangeCallback = Arc::new(move |_t, _m, paths| {
            sink.lock().unwrap().extend(paths.iter().cloned());
        });
        let worker = Arc::new(SweepWorker::spawn_with_debounce(
            tokio::runtime::Handle::current(),
            history.clone(),
            cb,
            Duration::from_millis(5),
        ));
        Fx {
            _dirs: (cfg, proj),
            history,
            worker,
            root,
            got,
        }
    }

    fn task_writes(f: &Fx) -> Vec<String> {
        let db = f.history.db();
        let g = db.lock().unwrap();
        g.fh_list_task_writes("t").unwrap()
    }

    /// Give the sweep worker time to run.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    #[tokio::test]
    async fn natural_exit_credits_writes_after_hand_off() {
        let f = fx();
        open_window(9001, f.history.clone(), f.worker.clone(), "t", "m");
        std::fs::write(f.root.join("built.out"), "artifact").unwrap();
        assert!(on_command_finished(9001));
        settle().await;
        assert!(
            task_writes(&f).contains(&"built.out".to_string()),
            "{:?}",
            task_writes(&f)
        );
        assert!(!has_window(9001));
    }

    #[tokio::test]
    async fn killed_command_credits_nothing() {
        let f = fx();
        open_window(9002, f.history.clone(), f.worker.clone(), "t", "m");
        std::fs::write(f.root.join("partial.out"), "x").unwrap();
        on_session_closed(9002);
        assert!(!on_command_finished(9002));
        settle().await;
        assert!(!task_writes(&f).contains(&"partial.out".to_string()));
        assert!(f.got.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn user_save_during_window_is_not_credited() {
        let f = fx();
        open_window(9003, f.history.clone(), f.worker.clone(), "t", "m");
        let mine = f.root.join("notes.md");
        std::fs::write(&mine, "user typed this").unwrap();
        FileHistory::note_user_save(&mine);
        // Outlast the edit-tool grace so only the window's own record can exclude it.
        tokio::time::sleep(Duration::from_millis(5200)).await;
        std::fs::write(f.root.join("cmd.out"), "y").unwrap();
        assert!(on_command_finished(9003));
        settle().await;
        let w = task_writes(&f);
        assert!(w.contains(&"cmd.out".to_string()), "{w:?}");
        assert!(!w.contains(&"notes.md".to_string()), "{w:?}");
    }

    #[tokio::test]
    async fn window_past_the_cap_credits_nothing() {
        let f = fx();
        let Some(old) = Instant::now().checked_sub(WINDOW_CAP + Duration::from_secs(1)) else {
            return;
        };
        open_window_at(9004, f.history.clone(), f.worker.clone(), "t", "m", old);
        std::fs::write(f.root.join("late.out"), "z").unwrap();
        assert!(!on_command_finished(9004));
        settle().await;
        assert!(!task_writes(&f).contains(&"late.out".to_string()));
    }

    #[tokio::test]
    async fn next_command_checkpoint_drops_the_window() {
        let f = fx();
        open_window(9005, f.history.clone(), f.worker.clone(), "t", "m");
        drop_for_task(&f.history, "t");
        assert!(!has_window(9005));
        assert!(!on_command_finished(9005));
    }
}
