mod note;
#[cfg(test)]
mod test_context;
mod translations;
mod watch;
pub mod widget;

use std::env;
use std::ffi::OsString;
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

fn utf8_args(args: impl IntoIterator<Item = OsString>) -> Option<Vec<String>> {
    args.into_iter().map(|arg| arg.into_string().ok()).collect()
}

fn bad_emit_args(args: &[String]) -> bool {
    if args.get(1).map(String::as_str) != Some("emit") {
        return false;
    }
    let dir_ok = args.get(2).is_some_and(|dir| !dir.is_empty());
    let helper_ok = args.get(3).is_some_and(|helper| {
        !helper.is_empty() && !helper.contains(['"', '\n', '\r', '\\'])
    });
    args.len() > 4 || !(dir_ok && helper_ok)
}
#[must_use = "the exit code must be returned to the caller"]
pub fn run() -> ExitCode {
    let Some(args) = utf8_args(env::args_os()) else {
        eprintln!("noctalia: arguments must be valid UTF-8");
        return ExitCode::FAILURE;
    };
    if bad_emit_args(&args) {
        eprintln!("noctalia: emit takes a target directory and a helper name");
        return ExitCode::FAILURE;
    }
    let code = noctalia_rs::run(&build_plugin());
    if code == ExitCode::SUCCESS
        && args.get(1).map(String::as_str) == Some("emit")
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
        if fixed.contains(&format!("\"{role}\""))
            || fixed.contains(&format!("'{role}'"))
        {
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
    fn prune_bridge_drops_retired_roles_but_rejects_shared_lines() {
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
        let source = "roles = { \"outline\", \"primary\" }\n";
        assert!(prune_bridge(source).is_err());
    }

    #[test]
    fn prune_bridge_rejects_a_single_quoted_retired_role() {
        let source = "roles = {\n  'outline',\n}\n";
        assert!(prune_bridge(source).is_err());
    }

    #[test]
    fn non_utf8_arguments_are_rejected() {
        use std::os::unix::ffi::OsStringExt;
        let args = [OsString::from("inkbit"), OsString::from_vec(vec![0xff])];
        assert!(utf8_args(args).is_none());
        let args = [OsString::from("inkbit"), OsString::from("serve")];
        assert_eq!(
            utf8_args(args),
            Some(vec!["inkbit".to_owned(), "serve".to_owned()])
        );
    }

    #[test]
    fn emit_arguments_are_checked() {
        let words = |list: &[&str]| {
            list.iter()
                .copied()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert!(!bad_emit_args(&words(&[
            "inkbit",
            "emit",
            "out",
            "inkbit-helper"
        ])));
        assert!(!bad_emit_args(&words(&[
            "inkbit", "serve", "data", "spool"
        ])));
        assert!(bad_emit_args(&words(&["inkbit", "emit", "out"])));
        assert!(bad_emit_args(&words(&[
            "inkbit",
            "emit",
            "out",
            "inkbit-helper",
            "extra"
        ])));
        assert!(bad_emit_args(&words(&[
            "inkbit",
            "emit",
            "",
            "inkbit-helper"
        ])));
        assert!(bad_emit_args(&words(&["inkbit", "emit", "out", ""])));
        assert!(bad_emit_args(&words(&["inkbit", "emit", "out", "a\"b"])));
        assert!(bad_emit_args(&words(&["inkbit", "emit", "out", "a\\b"])));
        assert!(bad_emit_args(&words(&["inkbit", "emit", "out", "a\nb"])));
    }

    #[test]
    fn translation_keys_cover_the_manifest_without_duplicates() {
        use std::collections::HashSet;
        let mut keys = HashSet::new();
        for (key, _) in TRANSLATIONS {
            assert!(keys.insert(*key), "duplicate translation key {key}");
        }
        for line in include_str!("../noctalia.toml").lines() {
            if line.contains("label_key") || line.contains("description_key") {
                let key = line.split('"').nth(1).expect("manifest key");
                assert!(
                    keys.contains(key),
                    "manifest key {key} has no translation"
                );
            }
        }
    }
}
