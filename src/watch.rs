//! Watch the parent directory, not the note file, so creation, deletion,
//! and atomic saves that replace the inode are still noticed.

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

const STATE_KEY: &str = "inkbit.state";

const DEBOUNCE: Duration = Duration::from_millis(25);
const SETTLE_MAX: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
struct Watching {
    source: PathBuf,
    path: PathBuf,
    section: Option<String>,
    parent_id: Option<(u64, u64)>,
    target_id: Option<(u64, u64)>,
}

static WATCHING: Mutex<Option<Watching>> = Mutex::new(None);
static WATCHER: Mutex<Option<RecommendedWatcher>> = Mutex::new(None);
static SEEN: Mutex<Option<State>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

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
// Repointing a symlink in another directory raises no event on the
// resolved parent watch. Forced or generation-changed renders notice.
pub fn configure(path: &Path, section: Option<&str>) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok();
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
pub fn stop() {
    *lock(&WATCHING) = None;
    *lock(&WATCHER) = None;
    *lock(&SEEN) = None;
    bump();
}

pub fn remember(state: State) -> bool {
    let mut seen = lock(&SEEN);
    if *seen == Some(state) {
        return false;
    }
    *seen = Some(state);
    true
}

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

        let target = target_dir.join("real.md");
        fs::write(&target, "text").expect("target");
        let link = link_dir.join("link.md");
        symlink(&target, &link).expect("symlink");
        assert!(configure(&link, None).is_some());
        let _ = remember(State::Content);

        fs::remove_file(&target).expect("delete target");
        let deleted = wait_for(State::Problem(Problem::MissingFile));
        assert!(deleted, "settle should notice the deletion");

        assert!(configure(&link, None).is_some());

        fs::write(&target, "").expect("recreate target");
        let reached = wait_for(State::Empty);
        let last = seen();
        stop();
        assert!(reached, "recreated target, seen {last:?}");

        let first = first_dir.join("real.md");
        fs::write(&first, "text").expect("first target");
        let link = link_dir.join("link2.md");
        symlink(&first, &link).expect("symlink");
        assert!(configure(&link, None).is_some());
        let _ = remember(State::Content);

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

        let parent_dir = directory.join("parent");
        let moved_dir = directory.join("parent-old");
        fs::create_dir(&parent_dir).expect("parent dir");
        let target = parent_dir.join("note.md");
        fs::write(&target, "text").expect("target");
        assert!(configure(&target, None).is_some());
        let _ = remember(State::Content);

        fs::rename(&parent_dir, &moved_dir).expect("move parent");
        fs::create_dir(&parent_dir).expect("recreate parent");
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
        assert!(configure(&missing, Some("Todo")).is_some());
        let watching = lock(&WATCHING);
        let installed = watching.as_ref().expect("watching installed");
        assert_eq!(installed.source, missing);
        assert_eq!(installed.section.as_deref(), Some("Todo"));
        drop(watching);
        stop();
    }
}
