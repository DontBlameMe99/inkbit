//! Test contexts: a plugin request without the bridge.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use noctalia_rs::{Context, Parts};
use serde_json::{Value, json};

static NEXT: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Serializes tests that touch the process-wide watcher and render caches.
pub fn lock() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A fresh directory, usable as a plugin data dir and a note's home.
pub fn temp_dir() -> PathBuf {
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let path =
        env::temp_dir().join(format!("inkbit-test-{}-{index}", process::id()));
    let _ = fs::create_dir_all(&path);
    path
}

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per request part the handler reads"
)]
pub fn context(
    event: &str,
    config: Value,
    state: Value,
    host: Value,
) -> Context {
    context_at(&temp_dir(), event, json!({}), config, state, host)
}

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per request part the handler reads"
)]
pub fn context_at(
    directory: &Path,
    event: &str,
    payload: Value,
    config: Value,
    state: Value,
    host: Value,
) -> Context {
    Context::new(
        Parts {
            entry: "test".to_owned(),
            event: event.to_owned(),
            payload,
            config,
            state,
            host,
            data_dir: directory.to_path_buf(),
        },
        crate::build_plugin().translations_value(),
    )
}
