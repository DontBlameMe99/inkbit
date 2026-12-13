mod note;
#[cfg(test)]
mod test_context;
mod translations;
mod watch;
pub mod widget;

use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Mutex, MutexGuard, PoisonError};

use noctalia_rs::Plugin;

use self::translations::TRANSLATIONS;
use self::widget::update as widget;

/// Locks plugin state, recovering from poisoning so a panic in one handler
/// does not wedge every later event.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

include!(concat!(env!("OUT_DIR"), "/generated.rs"));
#[must_use]
pub(crate) fn build_plugin() -> Plugin {
    let mut plugin = plugin();
    for (key, value) in TRANSLATIONS {
        plugin = plugin.tr(*key, *value);
    }
    plugin
        .asset("README.md", include_bytes!("../assets/README.md"))
        .asset(
            "thumbnail.webp",
            include_bytes!("../assets/inkbit-thumbnail.webp"),
        )
}
#[must_use = "the exit code must be returned to the caller"]
pub fn run() -> ExitCode {
    let args: Vec<String> = env::args().take(5).collect();
    let emit = args.get(1).map(String::as_str) == Some("emit");
    if emit && args.get(4).is_some() {
        eprintln!("noctalia: emit takes a target directory and a helper name");
        return ExitCode::FAILURE;
    }
    let code = noctalia_rs::run(&build_plugin());
    if code == ExitCode::SUCCESS
        && emit
        && let Some(dir) = args.get(2)
        && let Err(error) =
            prune_bridge_file(&Path::new(dir).join("lib/bridge.luau"))
    {
        eprintln!("noctalia: {error}");
        return ExitCode::FAILURE;
    }
    code
}

/// noctalia-rs still lists `surface_variant` and `outline` as color roles,
/// which the plugin validator rejects. Remove those lines from the bridge
/// `emit` just wrote. Drop this once the crate stops emitting them.
const RETIRED: [&str; 2] = ["surface_variant", "outline"];

fn prune_bridge_file(path: &Path) -> io::Result<()> {
    let source = fs::read_to_string(path)?;
    let fixed = prune_bridge(&source)?;
    if fixed != source {
        fs::write(path, fixed)?;
    }
    Ok(())
}

fn prune_bridge(source: &str) -> io::Result<String> {
    let mut fixed = String::with_capacity(source.len());
    for line in source.lines() {
        let trimmed = line.trim();
        let role = trimmed.strip_prefix('"').and_then(|rest| {
            rest.strip_suffix("\",").or_else(|| rest.strip_suffix('"'))
        });
        if role.is_some_and(|candidate| RETIRED.contains(&candidate)) {
            continue;
        }
        fixed.push_str(line);
        fixed.push('\n');
    }
    for role in RETIRED {
        if fixed.contains(&format!("\"{role}\"")) {
            return Err(io::Error::other(format!(
                "the bridge still lists {role}"
            )));
        }
    }
    Ok(fixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_bridge_drops_retired_color_roles() {
        let source = "local COLOR_ROLES = {\n  \"surface_variant\",\n  \"outline\",\n  \"primary\",\n}\n";
        assert_eq!(
            prune_bridge(source).expect("pruned"),
            "local COLOR_ROLES = {\n  \"primary\",\n}\n"
        );
        let source = "roles = {\n  \"primary\",\n  \"outline\"\n}\n";
        assert_eq!(
            prune_bridge(source).expect("pruned"),
            "roles = {\n  \"primary\",\n}\n"
        );
    }

    #[test]
    fn prune_bridge_rejects_a_retired_role_sharing_a_line() {
        let source = "roles = { \"outline\", \"primary\" }\n";
        assert!(prune_bridge(source).is_err());
    }
}
