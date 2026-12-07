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
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noctalia_rs::Op;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::json;

use crate::note::{self, State};
use crate::sync::lock;

/// The state key the generated bridge watches. `noctalia_rs` builds it from the
/// plugin id, so it stays `inkbit.state` while the id is `dontblameme/inkbit`.
pub const STATE_KEY: &str = "inkbit.state";

const DEBOUNCE: Duration = Duration::from_millis(25);

#[derive(Clone, Debug)]
struct Target {
    path: PathBuf,
    section: Option<String>,
}

struct Installed {
    parent: PathBuf,
}

static TARGET: Mutex<Option<Target>> = Mutex::new(None);
static INSTALLED: Mutex<Option<Installed>> = Mutex::new(None);
static WATCHER: Mutex<Option<RecommendedWatcher>> = Mutex::new(None);
static SEEN: Mutex<Option<State>> = Mutex::new(None);

/// Points the watcher at `path`. Returns false when watching failed and the
/// widget will only refresh on its own events.
#[must_use]
pub fn configure(path: &Path, section: Option<String>) -> bool {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let parent = target
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf();
    *lock(&TARGET) = Some(Target {
        path: target,
        section,
    });

    let mut installed = lock(&INSTALLED);
    if installed
        .as_ref()
        .is_some_and(|current| current.parent == parent)
    {
        return true;
    }

    let mut watcher = lock(&WATCHER);
    *watcher = None;
    *installed = None;
    let started = start(&parent);
    if started.is_err() {
        return false;
    }
    *watcher = started.ok();
    *installed = Some(Installed { parent });
    true
}

/// Stops watching, used when no note is configured and on exit.
pub fn stop() {
    *lock(&WATCHER) = None;
    *lock(&INSTALLED) = None;
    *lock(&TARGET) = None;
    *lock(&SEEN) = None;
}

/// Records the state that was last handled. Returns whether it changed.
#[must_use]
pub fn remember(state: &State) -> bool {
    let mut seen = lock(&SEEN);
    if seen.as_ref() == Some(state) {
        return false;
    }
    *seen = Some(state.clone());
    true
}

/// A value the host has not seen yet, used to make a state tick visible.
#[must_use]
pub fn tick() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn start(parent: &Path) -> notify::Result<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(handle)?;
    watcher.watch(parent, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

fn handle(incoming: notify::Result<notify::Event>) {
    let Ok(event) = incoming else {
        return;
    };
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }
    let Some(target) = lock(&TARGET).clone() else {
        return;
    };
    if !event.paths.iter().any(|path| same_file(path, &target.path)) {
        return;
    }
    // Editors truncate then write, so let the save settle before reading.
    thread::sleep(DEBOUNCE);
    let state = note::read(&target.path, target.section.as_deref());
    if remember(&state) {
        emit(&Op::state(STATE_KEY, json!({ "tick": tick() })));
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
    lock(&SEEN).clone()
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
        let _ = remember(&State::Empty);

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
    fn a_symlink_target_is_watched() {
        let _guard = test_context::lock();
        let directory = test_context::temp_dir();
        let target = directory.join("real.md");
        fs::write(&target, "").expect("target");
        let link = directory.join("link.md");
        symlink(&target, &link).expect("symlink");
        assert!(configure(&link, None));
        let _ = remember(&State::Empty);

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
