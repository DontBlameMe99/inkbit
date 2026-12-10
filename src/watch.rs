//! Watching the note without waking up while nothing happens.
//!
//! One inotify watcher sits on the note's parent directory, so a file that is
//! created later, replaced by an editor's atomic save, or deleted is still
//! noticed. When the note's state changes the watcher publishes a state tick.
//! The host delivers that tick back as a render, so every bar op still comes
//! out of the normal request path and nothing polls.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use crate::lock;
use crate::note::{self, Kind, State};
use noctalia_rs::Op;
use notify::{
    Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode,
    Watcher,
};
use serde_json::json;

/// The state key the generated bridge watches. `noctalia_rs` builds it from the
/// plugin id, so it stays `inkbit.state` while the id is `dontblameme/inkbit`.
pub const STATE_KEY: &str = "inkbit.state";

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
    kind: Kind,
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
/// Points the watcher at `path`. Returns false when watching failed and the
/// widget will only refresh on its own events.
///
/// Repointing a symlink that lives in another directory generates no event
/// on the resolved parent watch, so it is picked up at the next render that
/// reaches `configure`: a forced or generation-changed one.
pub fn configure(path: &Path, section: Option<&str>) -> bool {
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
    if unchanged {
        if let Some(current) = watching.as_mut() {
            if current.section.as_deref() != section {
                current.section = section.map(str::to_owned);
                bump();
            }
            current.target_id = identity(&resolved);
        }
        return true;
    }
    // The target is gone. Keeping the current watch is only right when the
    // symlink still points at the current target and its parent directory
    // is still the same inode. A repointed link or a replaced parent falls
    // through and rewatches the intended path instead of parking forever.
    let reuse = canonical.is_none()
        && watching.as_ref().is_some_and(|current| {
            current.source == path
                && intended.as_deref() == Some(current.path.as_path())
                && identity(
                    current.path.parent().unwrap_or_else(|| Path::new("/")),
                ) == current.parent_id
        });
    if reuse {
        if let Some(current) = watching.as_mut() {
            if current.section.as_deref() != section {
                current.section = section.map(str::to_owned);
                bump();
            }
            // The target is deleted, so its old inode identity is stale.
            current.target_id = None;
        }
        return true;
    }
    *watching = None;
    drop(watching);

    bump();
    let Ok(watcher) = start(&parent) else {
        *lock(&WATCHER) = None;
        return false;
    };
    *lock(&WATCHER) = Some(watcher);
    *lock(&WATCHING) = Some(Watching {
        source: path.to_path_buf(),
        path: resolved.clone(),
        kind: Kind::of(path),
        section: section.map(str::to_owned),
        parent_id,
        target_id: identity(&resolved),
    });
    true
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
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

fn start(parent: &Path) -> notify::Result<RecommendedWatcher> {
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
        let rescan = drain(receiver, first);
        let watching = lock(&WATCHING).clone();
        let Some(target) = watching else {
            continue;
        };
        let sampled = generation();
        let resolved = target
            .source
            .canonicalize()
            .unwrap_or_else(|_| target.path.clone());
        let parent_id = resolved.parent().and_then(identity);
        let moved = resolved != target.path || parent_id != target.parent_id;
        let state = note::read_with_kind(
            &resolved,
            target.kind,
            target.section.as_deref(),
        );
        // A newer event, reconfigure, or stop landed during the read. The
        // read may be stale, and the queued event settles it again.
        if generation() != sampled {
            continue;
        }
        let changed = remember(state);
        if changed || rescan || moved {
            emit(&Op::state(STATE_KEY, json!({ "tick": generation() })));
        }
    }
}

fn drain(receiver: &Receiver<bool>, first: bool) -> bool {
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
    let by_name = path
        .file_name()
        .is_some_and(|name| Some(name) == target.file_name());
    by_name || target_id.is_some_and(|id| identity(path) == Some(id))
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
pub fn seen() -> Option<State> {
    *lock(&SEEN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    use crate::test_context;

    #[test]
    fn a_symlink_target_is_watched() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let target = directory.join("real.md");
        fs::write(&target, "").expect("target");
        let link = directory.join("link.md");
        symlink(&target, &link).expect("symlink");
        assert!(configure(&link, None));
        let _ = remember(State::Empty);

        fs::write(&target, "text").expect("write");

        let reached = (0..100).any(|_| {
            if seen() == Some(State::Content) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
            false
        });
        stop();
        assert!(reached);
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
        assert!(configure(&link, None));
        let _ = remember(State::Content);

        fs::remove_file(&link).expect("unlink");
        symlink(&second, &link).expect("repoint");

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
    fn a_write_through_a_hardlink_is_noticed() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let path = directory.join("note.md");
        fs::write(&path, "text").expect("note");
        assert!(configure(&path, None));
        let _ = remember(State::Content);

        let alias = directory.join("alias.md");
        fs::hard_link(&path, &alias).expect("hardlink");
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
        assert!(configure(&path, None));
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

        let reached = (0..100).any(|_| {
            if seen() == Some(State::Content) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
            false
        });
        stop_writer.store(true, AtomicOrdering::Relaxed);
        let _ = writer.join();
        stop();
        assert!(reached);
    }

    #[test]
    fn a_recreated_cross_directory_target_is_noticed() {
        use crate::note::Problem;
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let link_dir = directory.join("links");
        let target_dir = directory.join("targets");
        fs::create_dir_all(&link_dir).expect("link dir");
        fs::create_dir_all(&target_dir).expect("target dir");
        let target = target_dir.join("real.md");
        fs::write(&target, "text").expect("target");
        let link = link_dir.join("link.md");
        symlink(&target, &link).expect("symlink");
        assert!(configure(&link, None));
        let _ = remember(State::Content);

        fs::remove_file(&target).expect("delete target");
        let deleted = (0..100).any(|_| {
            if seen() == Some(State::Problem(Problem::MissingFile)) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
            false
        });
        assert!(deleted, "settle should notice the deletion");

        // The render after the delete tick reaches configure with the
        // target still gone. It must keep watching the target directory.
        assert!(configure(&link, None));

        fs::write(&target, "").expect("recreate target");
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
    fn a_repoint_to_a_missing_target_rewatches_the_new_directory() {
        use crate::note::Problem;

        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let link_dir = directory.join("links");
        let first_dir = directory.join("first");
        let second_dir = directory.join("second");
        for dir in [&link_dir, &first_dir, &second_dir] {
            fs::create_dir_all(dir).expect("dirs");
        }
        let first = first_dir.join("real.md");
        fs::write(&first, "text").expect("first target");
        let link = link_dir.join("link.md");
        symlink(&first, &link).expect("symlink");
        assert!(configure(&link, None));
        let _ = remember(State::Content);

        // Delete the target and repoint the link at a missing file in
        // another directory before the next configure.
        fs::remove_file(&first).expect("delete first target");
        let second = second_dir.join("other.md");
        fs::remove_file(&link).expect("unlink");
        symlink(&second, &link).expect("repoint");
        assert!(configure(&link, None));
        let _ = remember(State::Problem(Problem::MissingFile));

        fs::write(&second, "").expect("create second target");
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
    fn a_replaced_target_parent_is_rewatched_after_recreation() {
        use crate::note::Problem;
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let target_dir = directory.join("targets");
        fs::create_dir_all(&target_dir).expect("target dir");
        let target = target_dir.join("note.md");
        fs::write(&target, "text").expect("target");
        assert!(configure(&target, None));
        let _ = remember(State::Content);

        // Replace the parent directory and delete the target inside it
        // before the next configure.
        fs::remove_file(&target).expect("delete target");
        fs::remove_dir(&target_dir).expect("remove parent");
        fs::create_dir(&target_dir).expect("recreate parent");
        assert!(configure(&target, None));
        let _ = remember(State::Problem(Problem::MissingFile));

        fs::write(&target, "").expect("recreate target");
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
}

#[cfg(test)]
mod prop_tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};

    use std::thread;
    use std::time::Duration;

    use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind};
    use notify::{Event, EventKind};
    use proptest::collection::vec;
    use proptest::prelude::{Just, ProptestConfig};
    use proptest::prop_assert;
    use proptest::prop_assert_eq;
    use proptest::prop_assume;
    use proptest::prop_oneof;
    use proptest::proptest;
    use proptest::strategy::Strategy;

    use super::*;
    use crate::note::Problem;
    use crate::test_context;

    struct RemoveOnDrop(PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_note() -> (RemoveOnDrop, PathBuf) {
        let directory = test_context::temp_dir();
        let cleanup = RemoveOnDrop(directory.clone());
        let path = directory.join("note.md");
        fs::write(&path, "").expect("fixture note");
        (cleanup, path)
    }

    fn kind_of(index: u8) -> (EventKind, bool) {
        match index {
            0 => (EventKind::Access(AccessKind::Any), true),
            1 => (EventKind::Create(CreateKind::Any), false),
            2 => (EventKind::Modify(ModifyKind::Any), false),
            3 => (EventKind::Remove(RemoveKind::Any), false),
            _ => (EventKind::Any, false),
        }
    }

    fn state_strategy() -> impl Strategy<Value = State> {
        prop_oneof![
            Just(State::Unset),
            Just(State::Empty),
            Just(State::Content),
            Just(State::Problem(Problem::MissingFile)),
            Just(State::Problem(Problem::MissingHeading)),
            Just(State::Problem(Problem::NotAbsolute)),
            Just(State::Problem(Problem::Unreadable)),
        ]
    }

    fn section_strategy() -> impl Strategy<Value = Option<String>> {
        prop_oneof![
            Just(None),
            Just(Some("Todo".to_owned())),
            Just(Some("Later".to_owned())),
            Just(Some(String::new())),
        ]
    }

    fn read_state(path: &Path, section: Option<&str>) -> State {
        note::read(path, section)
    }

    fn wait_for(wanted: State) -> bool {
        for _ in 0..150 {
            if seen() == Some(wanted) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        #[test]
        fn watcher_errors_and_note_events_are_the_ones_that_count(
            case in (
                0u8..5,
                vec(prop_oneof![
                    Just("note.md".to_owned()),
                    Just("other.md".to_owned()),
                    Just("deep/note.md".to_owned()),
                    Just("sub/other.txt".to_owned()),
                    Just(String::new()),
                    Just(".".to_owned()),
                ], 0..3),
                0u8..2,
                0u8..2,
            )
        ) {
            let (kind_index, names, error_flag, watching_flag) = case;
            let _guard = test_context::lock();
            let (_cleanup, fixture_path) = fixture_note();
            if watching_flag == 0 {
                stop();
            } else {
                prop_assert!(configure(&fixture_path, None));
            }
            let (kind, is_access) = kind_of(kind_index);
            let paths: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
            let expected = if error_flag != 0 {
                Some(true)
            } else if watching_flag == 0 || is_access {
                None
            } else if paths.is_empty() {
                Some(true)
            } else if paths
                .iter()
                .any(|path| path.file_name() == Some(OsStr::new("note.md")))
            {
                Some(false)
            } else {
                None
            };
            let incoming = if error_flag != 0 {
                Err(notify::Error::generic("watch failed"))
            } else {
                let mut event = Event::new(kind);
                event.paths = paths;
                Ok(event)
            };
            prop_assert_eq!(about_the_note(&incoming), expected);
            stop();
        }

        #[test]
        fn remember_changes_only_when_the_state_does(
            states in vec(state_strategy(), 0..12)
        ) {
            let _guard = test_context::lock();
            stop();
            let mut model: Option<State> = None;
            for state in &states {
                let changed = model.as_ref() != Some(state);
                prop_assert_eq!(remember(*state), changed);
                model = Some(*state);
            }
            stop();
        }

        #[test]
        fn reconfiguring_the_same_note_only_updates_the_section(
            case in (section_strategy(), section_strategy())
        ) {
            let (first, second) = case;
            let _guard = test_context::lock();
            let (_cleanup, fixture_path) = fixture_note();
            stop();
            prop_assert!(configure(&fixture_path, first.as_deref()));
            prop_assert!(configure(&fixture_path, second.as_deref()));
            let watching = lock(&WATCHING);
            let installed = watching.as_ref().expect("watching installed");
            prop_assert_eq!(&installed.source, &fixture_path);
            prop_assert_eq!(&installed.section, &second);
            drop(watching);
            stop();
        }

        #[test]
        fn a_failed_configure_installs_nothing_and_can_retry(
            section in section_strategy()
        ) {
            let _guard = test_context::lock();
            stop();
            let directory = test_context::temp_dir();
            let _cleanup = RemoveOnDrop(directory.clone());
            let path = directory.join("missing/note.md");
            let (_fixture_cleanup, fixture_path) = fixture_note();
            let _ = remember(State::Content);
            prop_assert!(configure(&fixture_path, None));
            prop_assert!(!configure(&path, section.as_deref()));
            prop_assert!(lock(&WATCHING).is_none());
            prop_assert_eq!(seen(), Some(State::Content));
            let parent = path.parent().expect("parent");
            fs::create_dir_all(parent).expect("parent dir");
            prop_assert!(configure(&path, section.as_deref()));
            prop_assert!(lock(&WATCHING).is_some());
            stop();
        }

        #[test]
        fn a_burst_of_writes_publishes_the_settled_state(
            case in (
                vec(prop_oneof![
                    Just(String::new()),
                    Just("x\n".to_owned()),
                    Just("## Todo\nx\n".to_owned()),
                    Just("## Todo\n".to_owned()),
                    Just("## Other\ny\n".to_owned()),
                    Just("\n  \n".to_owned()),
                ], 1..8),
                0u8..2,
            )
        ) {
            let (writes, section_flag) = case;
            let _guard = test_context::lock();
            stop();
            let directory = test_context::temp_dir();
            let _cleanup = RemoveOnDrop(directory.clone());
            let path = directory.join("note.md");
            fs::write(&path, "").expect("empty note");
            let section = if section_flag == 0 {
                None
            } else {
                Some("Todo".to_owned())
            };
            prop_assert!(configure(&path, section.as_deref()));
            let initial = read_state(&path, section.as_deref());
            let _ = remember(initial);
            for text in &writes {
                fs::write(&path, text).expect("write");
            }
            let settled = read_state(&path, section.as_deref());
            prop_assume!(settled != initial);
            let reached = wait_for(settled);
            stop();
            prop_assert!(reached);
        }
    }
}
