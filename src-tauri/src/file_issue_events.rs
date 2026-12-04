//! The `file-issues-changed` event, which tells the frontend that the list returned by
//! `get_file_issues` may have changed, so it refetches only then instead of polling.
//!
//! Every writer of an issue source marks a shared [`FileIssuesChanged`] signal: the in-memory
//! [`crate::file_issues::FileIssueLog`], announced catalog reloads, `source.corruption` writes,
//! `source_file_issue` writes, and a [`LibraryWatcher`] on the music root for files that go
//! missing (or come back) outside the app. [`spawn_emitter`] turns bursts of marks into at most
//! one event per [`COALESCE_WINDOW`].

use anyhow::{Context, Result};
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

pub const FILE_ISSUES_CHANGED_EVENT: &str = "file-issues-changed";

/// Marks arriving within this long of the first one share a single event.
const COALESCE_WINDOW: Duration = Duration::from_secs(1);

/// Signal that the file issue list may have changed. Cheap to clone; all clones share one
/// signal. Marking never blocks and works whether or not an emitter is listening.
#[derive(Clone)]
pub struct FileIssuesChanged(Arc<watch::Sender<()>>);

impl Default for FileIssuesChanged {
    fn default() -> Self {
        Self(Arc::new(watch::channel(()).0))
    }
}

impl FileIssuesChanged {
    pub fn mark(&self) {
        self.0.send_replace(());
    }

    /// A receiver that sees marks made after this call (`has_changed`), for tests.
    #[cfg(test)]
    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}

/// Calls `emit` once per burst of marks: it waits for a mark, then for `window`, so marks made
/// during the window are folded into the same call. A mark made after the window has been
/// consumed always leads to another call, so the last change is never left unannounced.
/// Returns when `changed` and all its clones are dropped.
async fn coalesce_marks(changed: &FileIssuesChanged, window: Duration, emit: impl Fn()) {
    let mut marks = changed.0.subscribe();
    while marks.changed().await.is_ok() {
        tokio::time::sleep(window).await;
        marks.borrow_and_update();
        emit();
    }
}

/// Emit [`FILE_ISSUES_CHANGED_EVENT`] to the frontend whenever `changed` is marked, coalescing
/// bursts (see [`coalesce_marks`]).
pub fn spawn_emitter(app: tauri::AppHandle, changed: FileIssuesChanged) {
    use tauri::Emitter;
    tauri::async_runtime::spawn(async move {
        coalesce_marks(&changed, COALESCE_WINDOW, || {
            if let Err(e) = app.emit(FILE_ISSUES_CHANGED_EVENT, ()) {
                tracing::error!("Failed to emit {FILE_ISSUES_CHANGED_EVENT}: {e:#}");
            }
        })
        .await;
    });
}

/// Whether a filesystem event can change which library files exist, and so which sources have
/// a missing-file issue. Content and metadata changes can't; anything the backend could not
/// classify (or a dropped-events rescan request) might.
fn may_change_existence(event: &Event) -> bool {
    match event.kind {
        EventKind::Access(_)
        | EventKind::Modify(ModifyKind::Data(_))
        | EventKind::Modify(ModifyKind::Metadata(_)) => event.need_rescan(),
        EventKind::Any
        | EventKind::Create(_)
        | EventKind::Remove(_)
        | EventKind::Modify(_)
        | EventKind::Other => true,
    }
}

/// Watches the music root recursively and marks [`FileIssuesChanged`] when files are created,
/// removed, or renamed under it, so a file deleted (or restored) outside the app shows up as a
/// missing-file issue without polling. Cheap to clone; all clones share one watch.
#[derive(Clone)]
pub struct LibraryWatcher {
    changed: FileIssuesChanged,
    /// The active watch, replaced whenever the music root changes.
    current: Arc<Mutex<Option<RecommendedWatcher>>>,
    /// Generation of the latest [`LibraryWatcher::watch`] request; older requests that
    /// haven't been applied yet are skipped, so the last root requested wins.
    latest_request: Arc<AtomicU64>,
}

impl LibraryWatcher {
    pub fn new(changed: FileIssuesChanged) -> Self {
        Self {
            changed,
            current: Arc::new(Mutex::new(None)),
            latest_request: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Replace the current watch with one on `root`. Registering a recursive watch walks the
    /// whole tree, so this runs on a blocking thread. On failure the previous watch is dropped
    /// too, since it is on a root that is no longer the library.
    ///
    /// The request is ordered when this is called, not when the future runs: if `watch` is
    /// called again before this future finishes, the later root wins.
    pub fn watch(&self, root: PathBuf) -> impl Future<Output = Result<()>> + Send + 'static {
        let generation = self.latest_request.fetch_add(1, Ordering::SeqCst) + 1;
        let this = self.clone();
        async move {
            tokio::task::spawn_blocking(move || this.watch_blocking(&root, generation))
                .await
                .context("Library watcher task panicked")?
        }
    }

    fn watch_blocking(&self, root: &Path, generation: u64) -> Result<()> {
        let mut current = self
            .current
            .lock()
            .map_err(|_| anyhow::anyhow!("Library watcher mutex poisoned"))?;
        if generation != self.latest_request.load(Ordering::SeqCst) {
            tracing::debug!(root = %root.display(), "Skipping a superseded library watch");
            return Ok(());
        }
        // Stop the old watch first so its events don't outlive the root change.
        *current = None;
        let changed = self.changed.clone();
        let watched_root = root.display().to_string();
        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<Event>| match result {
                Ok(event) if may_change_existence(&event) => changed.mark(),
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(root = %watched_root, "Library watcher error: {e}");
                    // Events may have been lost, so let the frontend recheck.
                    changed.mark();
                }
            })
            .context("Failed to create library watcher")?;
        watcher
            .watch(root, RecursiveMode::Recursive)
            .with_context(|| format!("Failed to watch {}", root.display()))?;
        *current = Some(watcher);
        tracing::info!(root = %root.display(), "Watching library folder for file changes");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, DataChange, Flag, RemoveKind, RenameMode};
    use std::sync::atomic::AtomicUsize;

    const WINDOW: Duration = Duration::from_millis(100);

    /// Runs a coalescer over `changed`, returning a counter of its emits.
    fn spawn_counter(changed: &FileIssuesChanged) -> Arc<AtomicUsize> {
        let emits = Arc::new(AtomicUsize::new(0));
        let (changed, counter) = (changed.clone(), emits.clone());
        tokio::spawn(async move {
            coalesce_marks(&changed, WINDOW, || {
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .await;
        });
        emits
    }

    async fn settle() {
        tokio::time::sleep(WINDOW * 3).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_marks_emits_once() {
        let changed = FileIssuesChanged::default();
        let emits = spawn_counter(&changed);
        tokio::task::yield_now().await;

        (0..50).for_each(|_| changed.mark());
        settle().await;

        assert_eq!(emits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn no_marks_emit_nothing() {
        let changed = FileIssuesChanged::default();
        let emits = spawn_counter(&changed);
        settle().await;
        assert_eq!(emits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_mark_after_an_emit_emits_again() {
        let changed = FileIssuesChanged::default();
        let emits = spawn_counter(&changed);
        tokio::task::yield_now().await;

        changed.mark();
        settle().await;
        changed.mark();
        settle().await;

        assert_eq!(emits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_marks_keep_emitting_at_most_once_per_window() {
        let changed = FileIssuesChanged::default();
        let emits = spawn_counter(&changed);
        tokio::task::yield_now().await;

        for _ in 0..10 {
            changed.mark();
            tokio::time::sleep(WINDOW / 2).await;
        }
        settle().await;

        let n = emits.load(Ordering::SeqCst);
        assert!((3..=6).contains(&n), "expected 3..=6 emits, got {n}");
    }

    #[test]
    fn existence_changes_are_relevant_but_content_changes_are_not() {
        let relevant = [
            EventKind::Create(CreateKind::File),
            EventKind::Remove(RemoveKind::Folder),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Any,
        ];
        let irrelevant = [
            EventKind::Access(AccessKind::Any),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
        ];
        assert!(relevant
            .into_iter()
            .all(|kind| may_change_existence(&Event::new(kind))));
        assert!(irrelevant
            .into_iter()
            .all(|kind| !may_change_existence(&Event::new(kind))));
        let rescan = Event::new(EventKind::Access(AccessKind::Any)).set_flag(Flag::Rescan);
        assert!(may_change_existence(&rescan));
    }

    #[tokio::test]
    async fn deleting_a_file_under_the_watched_root_marks_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub").join("song.mp3");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"x").unwrap();
        let changed = FileIssuesChanged::default();
        let mut marks = changed.subscribe();
        let watcher = LibraryWatcher::new(changed.clone());
        watcher.watch(dir.path().to_path_buf()).await.unwrap();

        std::fs::remove_file(&file).unwrap();

        tokio::time::timeout(Duration::from_secs(5), marks.changed())
            .await
            .expect("deleting a watched file should mark the signal")
            .unwrap();
    }

    #[tokio::test]
    async fn the_last_requested_root_wins_even_if_an_earlier_request_finishes_later() {
        let (old_root, new_root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (old_file, new_file) = (old_root.path().join("a.mp3"), new_root.path().join("b.mp3"));
        std::fs::write(&old_file, b"x").unwrap();
        std::fs::write(&new_file, b"x").unwrap();
        let changed = FileIssuesChanged::default();
        let watcher = LibraryWatcher::new(changed.clone());

        let stale = watcher.watch(old_root.path().to_path_buf());
        watcher.watch(new_root.path().to_path_buf()).await.unwrap();
        stale.await.unwrap();

        let mut marks = changed.subscribe();
        std::fs::remove_file(&old_file).unwrap();
        let old_root_marked =
            tokio::time::timeout(Duration::from_millis(500), marks.changed()).await;
        assert!(
            old_root_marked.is_err(),
            "the superseded root is not watched"
        );
        std::fs::remove_file(&new_file).unwrap();
        tokio::time::timeout(Duration::from_secs(5), marks.changed())
            .await
            .expect("the latest root is watched")
            .unwrap();
    }
}
