//! Watching the note without waking up while nothing happens.
//!
//! One inotify watcher sits on the note's parent directory, so a file that is
//! created later, replaced by an editor's atomic save, or deleted is still
//! noticed. When the note's state changes the watcher publishes a state tick.
//! The host delivers that tick back as a render, so every bar op still comes
//! out of the normal request path and nothing polls.

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use crate::lock;
use crate::note::{self, Kind, State, identity};
use noctalia_rs::Op;
use notify::{
    Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode,
    Watcher,
};
use serde_json::json;

/// The state key the generated bridge watches. `noctalia_rs` builds it from the
/// plugin id, so it stays `inkbit.state` while the id is `dontblameme/inkbit`.
const STATE_KEY: &str = "inkbit.state";

/// How long the note gets to settle after a write before it is read.
const DEBOUNCE: Duration = Duration::from_millis(25);
/// The longest a settle waits before publishing an intermediate state, so a
/// writer that never pauses cannot starve the display.
const SETTLE_MAX: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
struct Watching {
    /// The configured path. Resolution is redone on every configure, so a
    /// repointed symlink or a replaced parent directory is picked up.
    source: PathBuf,
    path: PathBuf,
    section: Option<String>,
    parent_id: Option<(u64, u64)>,
    target_id: Option<(u64, u64)>,
}

static WATCHING: Mutex<Option<Watching>> = Mutex::new(None);
static WATCHER: Mutex<Option<RecommendedWatcher>> = Mutex::new(None);
static SEEN: Mutex<Option<State>> = Mutex::new(None);
/// Bumped on every accepted note event and every watch change, so a render
/// can tell an unchanged note from a changed one without touching the disk.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The current generation of the watched note.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

fn bump() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}
fn update_section(current: &mut Watching, section: Option<&str>) {
    if current.section.as_deref() != section {
        current.section = section.map(str::to_owned);
        bump();
    }
}
/// Points the watcher at `path`. Returns the resolved path to read the note
/// from, or `None` when watching failed and the widget will only refresh on
/// its own events. Reading the resolved path makes the render read and the
/// watcher settle read share one fingerprint cache entry, so a symlinked
/// note is not scanned twice per save.
///
/// Repointing a symlink that lives in another directory generates no event
/// on the resolved parent watch, so it is picked up at the next render that
/// reaches `configure`: a forced or generation-changed one.
pub fn configure(path: &Path, section: Option<&str>) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok();
    // With no canonical path the symlink target itself is the intended
    // path, so a later creation lands on a watched parent.
    let intended = if canonical.is_none() {
        intended_target(path)
    } else {
        None
    };
    let resolved = canonical
        .clone()
        .or_else(|| intended.clone())
        .unwrap_or_else(|| path.to_path_buf());
    let parent = resolved
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf();
    let parent_id = identity(&parent);

    let mut watching = lock(&WATCHING);
    let unchanged = watching.as_ref().is_some_and(|current| {
        current.source == path
            && current.path == resolved
            && current.parent_id == parent_id
    });
    // The target is gone. Keeping the current watch is only right when the
    // symlink still points at the current target and its parent directory
    // is still the same inode. A repointed link or a replaced parent falls
    // through and rewatches the intended path instead of parking forever.
    let reuse = !unchanged
        && canonical.is_none()
        && watching.as_ref().is_some_and(|current| {
            current.source == path
                && intended.as_deref() == Some(current.path.as_path())
                && identity(
                    current.path.parent().unwrap_or_else(|| Path::new("/")),
                ) == current.parent_id
        });
    if unchanged || reuse {
        if let Some(current) = watching.as_mut() {
            update_section(current, section);
            // On the reuse path the target is deleted, so its old inode
            // identity is stale.
            current.target_id =
                if unchanged { identity(&resolved) } else { None };
        }
        return Some(resolved);
    }
    *watching = None;
    drop(watching);

    bump();
    let Ok(watcher) = watch_parent(&parent) else {
        *lock(&WATCHER) = None;
        return None;
    };
    *lock(&WATCHER) = Some(watcher);
    *lock(&WATCHING) = Some(Watching {
        source: path.to_path_buf(),
        path: resolved.clone(),
        section: section.map(str::to_owned),
        parent_id,
        target_id: identity(&resolved),
    });
    Some(resolved)
}

/// The path a symlink at `source` points at, resolved lexically against
/// the link's parent directory. Used only when the target cannot be
/// canonicalized yet, so no filesystem access beyond the link itself.
fn intended_target(source: &Path) -> Option<PathBuf> {
    let target = fs::read_link(source).ok()?;
    let joined = if target.is_absolute() {
        target
    } else {
        source.parent()?.join(target)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other @ (Component::Prefix(_)
            | Component::RootDir
            | Component::Normal(_)) => {
                normalized.push(other.as_os_str());
            }
        }
    }
    Some(normalized)
}
/// Stops watching, used when no note is configured and on exit.
pub fn stop() {
    *lock(&WATCHING) = None;
    *lock(&WATCHER) = None;
    *lock(&SEEN) = None;
    bump();
}

/// Records the state that was last handled. Returns whether it changed.
pub fn remember(state: State) -> bool {
    let mut seen = lock(&SEEN);
    if *seen == Some(state) {
        return false;
    }
    *seen = Some(state);
    true
}

/// Forgets the handled state, so the next settle read reports a change.
pub fn forget() {
    *lock(&SEEN) = None;
}

fn watch_parent(parent: &Path) -> notify::Result<RecommendedWatcher> {
    let (sender, receiver) = mpsc::channel();
    let config = Config::default().with_event_kinds(
        EventKindMask::CREATE
            | EventKindMask::REMOVE
            | EventKindMask::MODIFY_NAME
            | EventKindMask::MODIFY_DATA
            | EventKindMask::MODIFY_META,
    );
    let mut watcher = RecommendedWatcher::new(
        move |event| {
            if let Some(rescan) = about_the_note(&event) {
                bump();
                let _ = sender.send(rescan);
            }
        },
        config,
    )?;
    watcher.watch(parent, RecursiveMode::NonRecursive)?;
    thread::spawn(move || settle(&receiver));
    Ok(watcher)
}
/// Whether an event means the note has to be read again. A watcher error counts
/// too: events may have been dropped and the state is no longer trustworthy.
fn about_the_note(incoming: &notify::Result<Event>) -> Option<bool> {
    let Ok(event) = incoming else {
        return Some(true);
    };
    if matches!(event.kind, EventKind::Access(_)) {
        return None;
    }
    let watching = lock(&WATCHING);
    let current = watching.as_ref()?;
    if event.need_rescan() || event.paths.is_empty() {
        return Some(true);
    }
    let parent = current.path.parent();
    let mut hit = false;
    let mut rescan = false;
    for path in &event.paths {
        if parent.is_some_and(|watched| path.as_path() == watched) {
            hit = true;
            rescan = true;
        } else if same_file(path, &current.path, current.target_id)
            || same_file(path, &current.source, None)
        {
            hit = true;
        }
    }
    hit.then_some(rescan)
}

/// Reads once the writes have stopped, so a save that arrives as several events
/// costs one read and publishes one tick.
fn settle(receiver: &Receiver<bool>) {
    while let Ok(first) = receiver.recv() {
        let rescan = debounce(receiver, first);
        let sampled = generation();
        let watching = lock(&WATCHING).clone();
        let Some(target) = watching else {
            continue;
        };
        let resolved = target
            .source
            .canonicalize()
            .unwrap_or_else(|_| target.path.clone());
        let parent_id = resolved.parent().and_then(identity);
        let moved = resolved != target.path || parent_id != target.parent_id;
        let state = note::read_with_kind(
            &resolved,
            Kind::of(&target.source),
            target.section.as_deref(),
        );
        // A newer event, reconfigure, or stop landed during the read. The
        // read may be stale, and the queued event settles it again.
        if generation() != sampled {
            continue;
        }
        if let Some(current) = &mut *lock(&WATCHING)
            && current.source == target.source
            && current.path == target.path
        {
            current.target_id = identity(&resolved);
        }
        let changed = remember(state);
        if changed || rescan || moved {
            emit(&Op::state(STATE_KEY, json!({ "tick": generation() })));
        }
    }
}

fn debounce(receiver: &Receiver<bool>, first: bool) -> bool {
    let mut rescan = first;
    let started = Instant::now();
    loop {
        let wait = DEBOUNCE.min(SETTLE_MAX.saturating_sub(started.elapsed()));
        if wait.is_zero() {
            return rescan;
        }
        match receiver.recv_timeout(wait) {
            Ok(flag) => rescan |= flag,
            Err(_) => return rescan,
        }
    }
}

fn same_file(
    path: &Path,
    target: &Path,
    target_id: Option<(u64, u64)>,
) -> bool {
    path.file_name()
        .is_some_and(|name| Some(name) == target.file_name())
        || target_id.is_some_and(|id| identity(path) == Some(id))
}

fn emit(op: &Op) {
    let Ok(line) = serde_json::to_string(op) else {
        return;
    };
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    use crate::note::Problem;
    use crate::test_context;

    fn seen() -> Option<State> {
        *lock(&SEEN)
    }

    fn wait_for(state: State) -> bool {
        (0..500).any(|_| {
            if seen() == Some(state) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
            false
        })
    }

    #[test]
    fn a_repointed_symlink_is_noticed() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let first = directory.join("real1.md");
        fs::write(&first, "text").expect("first target");
        let second = directory.join("real2.md");
        fs::write(&second, "").expect("second target");
        let link = directory.join("link.md");
        symlink(&first, &link).expect("symlink");
        assert!(configure(&link, None).is_some());
        let _ = remember(State::Content);

        fs::remove_file(&link).expect("unlink");
        symlink(&second, &link).expect("repoint");

        let reached = wait_for(State::Empty);
        stop();
        assert!(reached);
    }

    #[test]
    fn writes_through_a_recreated_hardlink_alias_are_noticed() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let path = directory.join("real.md");
        fs::write(&path, "text").expect("note");
        assert!(configure(&path, None).is_some());
        let _ = remember(State::Content);

        // Recreate the note under a new inode with the same state. The
        // settle that follows must refresh the tracked inode identity.
        let staged = directory.join("staged.md");
        fs::write(&staged, "text").expect("staged note");
        fs::remove_file(&path).expect("delete note");
        fs::rename(&staged, &path).expect("recreate note");
        let refreshed = (0..100).any(|_| {
            let watching = lock(&WATCHING);
            let fresh = watching
                .as_ref()
                .is_some_and(|current| current.target_id == identity(&path));
            drop(watching);
            if fresh {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
            false
        });
        assert!(refreshed, "settle should refresh the target identity");

        let alias = directory.join("alias.md");
        fs::hard_link(&path, &alias).expect("hard link");
        fs::write(&alias, "").expect("write through alias");
        let reached = (0..100).any(|_| {
            if seen() == Some(State::Empty) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
            false
        });
        stop();
        assert!(reached);
    }

    #[test]
    fn a_continuous_writer_cannot_starve_the_tick() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let path = directory.join("note.md");
        fs::write(&path, "").expect("empty note");
        assert!(configure(&path, None).is_some());
        let _ = remember(State::Empty);

        let stop_writer = Arc::new(AtomicBool::new(false));
        let writer = {
            let thread_stop = Arc::clone(&stop_writer);
            thread::spawn(move || {
                while !thread_stop.load(AtomicOrdering::Relaxed) {
                    let _ = fs::write(&path, "text");
                    thread::sleep(Duration::from_millis(5));
                }
            })
        };

        let reached = wait_for(State::Content);
        stop_writer.store(true, AtomicOrdering::Relaxed);
        let _ = writer.join();
        stop();
        assert!(reached);
    }

    #[test]
    fn a_gone_target_is_noticed_again_after_reconfigure() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let link_dir = directory.join("links");
        let target_dir = directory.join("targets");
        let first_dir = directory.join("first");
        let second_dir = directory.join("second");
        for dir in [&link_dir, &target_dir, &first_dir, &second_dir] {
            fs::create_dir_all(dir).expect("dirs");
        }

        // A deleted cross-directory target that comes back.
        let target = target_dir.join("real.md");
        fs::write(&target, "text").expect("target");
        let link = link_dir.join("link.md");
        symlink(&target, &link).expect("symlink");
        assert!(configure(&link, None).is_some());
        let _ = remember(State::Content);

        fs::remove_file(&target).expect("delete target");
        let deleted = wait_for(State::Problem(Problem::MissingFile));
        assert!(deleted, "settle should notice the deletion");

        // The render after the delete tick reaches configure with the
        // target still gone. It must keep watching the target directory.
        assert!(configure(&link, None).is_some());

        fs::write(&target, "").expect("recreate target");
        let reached = wait_for(State::Empty);
        let last = seen();
        stop();
        assert!(reached, "recreated target, seen {last:?}");

        // A repoint to a missing target in another directory.
        let first = first_dir.join("real.md");
        fs::write(&first, "text").expect("first target");
        let link = link_dir.join("link2.md");
        symlink(&first, &link).expect("symlink");
        assert!(configure(&link, None).is_some());
        let _ = remember(State::Content);

        // Delete the target and repoint the link at a missing file in
        // another directory before the next configure.
        fs::remove_file(&first).expect("delete first target");
        let second = second_dir.join("other.md");
        fs::remove_file(&link).expect("unlink");
        symlink(&second, &link).expect("repoint");
        let gone = wait_for(State::Problem(Problem::MissingFile));
        assert!(gone, "settle should notice the repoint");
        assert!(configure(&link, None).is_some());
        let _ = remember(State::Problem(Problem::MissingFile));

        fs::write(&second, "").expect("create second target");
        let reached = wait_for(State::Empty);
        let last = seen();
        stop();
        assert!(reached, "repointed target, seen {last:?}");

        // A replaced target parent, recreated before the next configure.
        // The old parent is renamed aside instead of deleted so its inode
        // stays alive and the new parent cannot reuse its identity.
        let parent_dir = directory.join("parent");
        let moved_dir = directory.join("parent-old");
        fs::create_dir(&parent_dir).expect("parent dir");
        let target = parent_dir.join("note.md");
        fs::write(&target, "text").expect("target");
        assert!(configure(&target, None).is_some());
        let _ = remember(State::Content);

        fs::rename(&parent_dir, &moved_dir).expect("move parent");
        fs::create_dir(&parent_dir).expect("recreate parent");
        // Deleting inside the moved directory settles the old watcher
        // against the now-missing target path.
        fs::remove_file(moved_dir.join("note.md"))
            .expect("delete moved target");
        let gone = wait_for(State::Problem(Problem::MissingFile));
        assert!(gone, "settle should notice the deletion");
        assert!(configure(&target, None).is_some());
        let _ = remember(State::Problem(Problem::MissingFile));

        fs::write(&target, "").expect("recreate target");
        let reached = wait_for(State::Empty);
        let last = seen();
        stop();
        assert!(reached, "replaced parent, seen {last:?}");
    }

    #[test]
    fn the_state_key_matches_the_generated_bridge_key() {
        assert_eq!(
            format!("{}.state", crate::build_plugin().state_key()),
            STATE_KEY
        );
    }

    #[test]
    fn forget_makes_the_next_remember_report_a_change() {
        let _guard = test_context::lock();
        stop();
        assert!(remember(State::Content));
        assert!(!remember(State::Content));
        forget();
        assert!(remember(State::Content));
        stop();
    }

    #[test]
    fn only_watch_errors_and_note_events_trigger_a_rescan() {
        use notify::Event;
        use notify::EventKind;
        use notify::event::{AccessKind, ModifyKind};

        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let path = directory.join("note.md");
        fs::write(&path, "").expect("note");
        assert!(configure(&path, None).is_some());
        let modify = || Event::new(EventKind::Modify(ModifyKind::Any));
        let mut other = modify();
        other.paths = vec![directory.join("other.md")];
        assert_eq!(about_the_note(&Ok(other)), None);
        let mut note = modify();
        note.paths = vec![path];
        assert_eq!(about_the_note(&Ok(note)), Some(false));
        let mut parent = modify();
        parent.paths = vec![directory.canonicalize().expect("canonicalize")];
        assert_eq!(about_the_note(&Ok(parent)), Some(true));
        assert_eq!(about_the_note(&Ok(modify())), Some(true));
        let access = Event::new(EventKind::Access(AccessKind::Any));
        assert_eq!(about_the_note(&Ok(access)), None);
        let error = Err(notify::Error::generic("watch failed"));
        assert_eq!(about_the_note(&error), Some(true));
        stop();
    }

    #[test]
    fn a_failed_configure_installs_nothing_and_can_retry() {
        let _guard = test_context::lock();
        stop();
        let directory = test_context::temp_dir();
        let missing = directory.join("missing/note.md");
        let fixture = directory.join("note.md");
        fs::write(&fixture, "").expect("fixture note");
        let _ = remember(State::Content);
        assert!(configure(&fixture, None).is_some());
        assert!(configure(&missing, None).is_none());
        assert!(lock(&WATCHING).is_none());
        assert_eq!(seen(), Some(State::Content));
        let parent = missing.parent().expect("parent");
        fs::create_dir_all(parent).expect("parent dir");
        assert!(configure(&missing, None).is_some());
        assert!(lock(&WATCHING).is_some());
        // Reconfiguring the same note only updates the section.
        assert!(configure(&missing, Some("Todo")).is_some());
        let watching = lock(&WATCHING);
        let installed = watching.as_ref().expect("watching installed");
        assert_eq!(installed.source, missing);
        assert_eq!(installed.section.as_deref(), Some("Todo"));
        drop(watching);
        stop();
    }
}
