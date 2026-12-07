//! `emit`, with retired color roles removed from the generated bridge.
//!
//! noctalia-rs still lists `surface_variant` and `outline`, which the plugin
//! validator rejects. Remove those lines after `emit` writes the bridge. Drop
//! this module once the crate stops emitting them.

use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use crate::build_plugin;

const RETIRED: [&str; 2] = ["surface_variant", "outline"];

pub fn run() -> Option<ExitCode> {
    let mut args = env::args().skip(1);
    if args.next().as_deref() != Some("emit") {
        return None;
    }
    let Some(dir) = args.next() else {
        return Some(failure("emit needs a target directory"));
    };
    let Some(helper) = args.next() else {
        return Some(failure("emit needs a helper name"));
    };

    Some(match emit(Path::new(&dir), &helper) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => failure(&error.to_string()),
    })
}

fn failure(message: &str) -> ExitCode {
    eprintln!("noctalia: {message}");
    ExitCode::FAILURE
}

fn emit(dir: &Path, helper: &str) -> io::Result<()> {
    build_plugin().emit(dir, helper)?;
    fs::copy(
        Path::new("assets/inkbit-thumbnail.webp"),
        dir.join("thumbnail.webp"),
    )?;

    let path = dir.join("lib/bridge.luau");
    let source = fs::read_to_string(&path)?;
    let fixed = prune_bridge(&source)?;
    if fixed != source {
        fs::write(&path, fixed)?;
    }

    Ok(())
}

fn prune_bridge(source: &str) -> io::Result<String> {
    let mut fixed = source.to_owned();
    for role in RETIRED {
        fixed = fixed.replace(&format!("  \"{role}\",\n"), "");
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
    }
}
