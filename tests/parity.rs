//! Real-host parity for the emitted plugin.
//!
//! These start a private headless Umbriel compositor and the real Noctalia
//! shell, install `inkbit/`, write the note fixtures, and capture the real
//! bar. Run them by hand with `cargo test --test parity -- --ignored`.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

const SCENARIO_TIMEOUT_SECS: &str = "120";

fn fixture(name: &str) -> (&'static str, &'static str, &'static str, bool) {
    match name {
        "content" => {
            ("content.md", "## Todo\n\n- [ ] buy milk\n", "Todo", false)
        }
        "hidden" => ("hidden.md", "## Todo\n\n", "Todo", true),
        "whole-file" => ("plain.txt", "plain text\n", "", false),
        _ => panic!("unknown scenario {name}"),
    }
}

fn run(name: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixtures = root.join("target/parity/fixtures");
    fs::create_dir_all(&fixtures).expect("fixtures");
    let (file, text, heading, hide) = fixture(name);
    let note = fixtures.join(file);
    fs::write(&note, text).expect("note fixture");

    let template = root.join("scenarios/parity.json");
    let source = fs::read_to_string(&template).expect("scenario");
    let scenario = source
        .replace("{{note}}", note.to_str().expect("utf8"))
        .replace("{{heading}}", heading)
        .replace("{{hide}}", if hide { "true" } else { "false" });
    let scenario_path = root.join(format!("target/parity/{name}.json"));
    fs::write(&scenario_path, scenario).expect("scenario");

    let out = format!("target/parity/{name}");
    let trace = format!("target/parity/{name}.trace.json");
    let ok = Command::new("timeout")
        .args([
            SCENARIO_TIMEOUT_SECS,
            "noctalia-harness",
            "parity",
            scenario_path.to_str().expect("utf8"),
            "--out",
            out.as_str(),
            "--trace",
            trace.as_str(),
        ])
        .status()
        .is_ok_and(|status| status.success());
    assert!(ok, "{name} parity run failed");
}

#[test]
#[ignore = "needs umbriel, noctalia, grim, dbus-run-session, and noctalia-harness"]
fn real_host_parity() {
    for name in ["content", "hidden", "whole-file"] {
        run(name);
    }
}
