//! Watching the note without waking up while nothing happens.
//!
//! One inotify watcher sits on the note's parent directory, so a file that is
//! created later, replaced by an editor's atomic save, or deleted is still
//! noticed. When the note's state changes the watcher publishes a state tick.
//! The host delivers that tick back as a render, so every bar op still comes
//! out of the normal request path and nothing polls.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use crate::note::{self, State};
use crate::sync::lock;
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

#[derive(Clone, Debug)]
struct Watching {
    /// The configured path, so an unchanged one is not resolved again, even if
    /// it now resolves somewhere else.
    source: PathBuf,
    path: PathBuf,
    section: Option<String>,
}

static WATCHING: Mutex<Option<Watching>> = Mutex::new(None);
static WATCHER: Mutex<Option<RecommendedWatcher>> = Mutex::new(None);
static SEEN: Mutex<Option<State>> = Mutex::new(None);
/// Bumped on every accepted note event and every watch change, so a render
/// can tell an unchanged note from a changed one without touching the disk.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The current generation of the watched note.
#[must_use]
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

fn bump() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}
/// Points the watcher at `path`. Returns false when watching failed and the
/// widget will only refresh on its own events.
#[must_use]
pub fn configure(path: &Path, section: Option<&str>) -> bool {
    let mut watching = lock(&WATCHING);
    if let Some(current) =
        watching.as_mut().filter(|current| current.source == path)
    {
        if current.section.as_deref() != section {
            current.section = section.map(str::to_owned);
            bump();
        }
        return true;
    }
    *watching = None;
    drop(watching);

    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let parent = resolved
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf();
    bump();
    let Ok(watcher) = start(&parent) else {
        *lock(&WATCHER) = None;
        return false;
    };
    *lock(&WATCHER) = Some(watcher);
    *lock(&WATCHING) = Some(Watching {
        source: path.to_path_buf(),
        path: resolved,
        section: section.map(str::to_owned),
    });
    true
}
/// Stops watching, used when no note is configured and on exit.
pub fn stop() {
    *lock(&WATCHING) = None;
    *lock(&WATCHER) = None;
    *lock(&SEEN) = None;
    bump();
}

/// Records the state that was last handled. Returns whether it changed.
#[must_use]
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
            if about_the_note(&event) {
                bump();
                let _ = sender.send(());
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
fn about_the_note(incoming: &notify::Result<Event>) -> bool {
    let Ok(event) = incoming else {
        return true;
    };
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    let watching = lock(&WATCHING);
    let Some(current) = watching.as_ref() else {
        return false;
    };
    event
        .paths
        .iter()
        .any(|path| same_file(path, &current.path))
}

/// Reads once the writes have stopped, so a save that arrives as several events
/// costs one read and publishes one tick.
fn settle(receiver: &Receiver<()>) {
    while receiver.recv().is_ok() {
        while receiver.recv_timeout(DEBOUNCE).is_ok() {}
        let watching = lock(&WATCHING).clone();
        let Some(target) = watching else {
            continue;
        };
        let state = note::read(&target.path, target.section.as_deref());
        if remember(state) {
            emit(&Op::state(STATE_KEY, json!({ "tick": generation() })));
        }
    }
}

fn same_file(path: &Path, target: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| Some(name) == target.file_name())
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
#[must_use]
pub fn seen() -> Option<State> {
    *lock(&SEEN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    use crate::test_context;

    #[expect(
        clippy::excessive_nesting,
        reason = "waiting on a real file watcher"
    )]
    #[test]
    fn a_note_write_reaches_the_watcher() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let path = directory.join("note.md");
        fs::write(&path, "").expect("empty note");
        assert!(configure(&path, None));
        let _ = remember(State::Empty);

        fs::write(&path, "text").expect("write");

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

    #[expect(
        clippy::excessive_nesting,
        reason = "waiting on a real file watcher"
    )]
    #[test]
    fn a_burst_of_writes_publishes_the_settled_state() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let path = directory.join("note.md");
        fs::write(&path, "").expect("empty note");
        assert!(configure(&path, None));
        let _ = remember(State::Content);

        for text in ["one", "", "two", ""] {
            fs::write(&path, text).expect("write");
        }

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

    #[expect(
        clippy::excessive_nesting,
        reason = "waiting on a real file watcher"
    )]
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

    #[expect(
        clippy::excessive_nesting,
        reason = "waiting on a real file watcher"
    )]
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
                true
            } else if watching_flag == 0 || is_access {
                false
            } else {
                paths.iter().any(|path| path.file_name() == Some(OsStr::new("note.md")))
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
