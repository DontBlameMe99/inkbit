//! Shared test scaffolding: a serial lock and fresh temp directories.

use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use noctalia_rs::compat::Parts;

use crate::lock as lock_state;

static NEXT: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Serializes tests that touch the process-wide watcher and render caches.
pub fn lock() -> MutexGuard<'static, ()> {
    lock_state(&TEST_LOCK)
}

/// A fresh directory, usable as a plugin data dir and a note's home.
pub fn temp_dir() -> PathBuf {
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-tmp")
        .join(format!("inkbit-test-{}-{index}", process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("temp dir");
    path
}

pub fn context(event: &str, config: serde_json::Value) -> noctalia_rs::Context {
    noctalia_rs::Context::new(
        Parts {
            entry: "test".to_owned(),
            event: event.to_owned(),
            payload: serde_json::json!({}),
            config,
            state: serde_json::json!({}),
            host: serde_json::json!({}),
            data_dir: temp_dir(),
        },
        crate::build_plugin().translations_value(),
    )
}
