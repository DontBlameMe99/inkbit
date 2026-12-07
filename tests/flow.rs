//! End-to-end test of the built plugin: the same spool protocol, entry
//! dispatch, and config channel the Noctalia bridge uses.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const NOW: i64 = 1_800_000_000_000;

struct Helper {
    child: Child,
    lines: Receiver<String>,
    boot: String,
    run_dir: PathBuf,
    config: Value,
    state: Value,
    sequence: usize,
    response: Value,
}

#[expect(
    clippy::excessive_nesting,
    reason = "the spool read loops mirror the bridge protocol"
)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "the payload is moved into the request"
)]
impl Helper {
    fn start(root: &Path) -> Self {
        Self::start_with(root, None)
    }

    fn start_with(root: &Path, open_bin: Option<&Path>) -> Self {
        let data = root.join("data");
        let spool = root.join("spool");
        fs::create_dir_all(&data).expect("data dir");
        fs::create_dir_all(&spool).expect("spool dir");
        let mut command = Command::new(env!("CARGO_BIN_EXE_inkbit"));
        command
            .arg("serve")
            .arg(&data)
            .arg(&spool)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if let Some(bin) = open_bin {
            let path = format!(
                "{}:{}",
                bin.display(),
                env::var("PATH").unwrap_or_default()
            );
            command.env("PATH", path);
        }
        let mut child = command.spawn().expect("helper");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for read in BufReader::new(stdout).lines() {
                let Ok(line) = read else {
                    break;
                };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let ready: Value = loop {
            let line = lines
                .recv_timeout(Duration::from_secs(5))
                .expect("ready line");
            let value: Value = serde_json::from_str(&line).expect("json");
            if value["control"] == json!("ready") {
                break value;
            }
        };
        Self {
            child,
            lines,
            boot: ready["boot"].as_str().expect("boot").to_owned(),
            run_dir: PathBuf::from(ready["spool"].as_str().expect("spool")),
            config: json!({}),
            state: json!({}),
            sequence: 0,
            response: json!({}),
        }
    }

    fn configure(&mut self, path: &Path, hide: bool) -> &mut Self {
        self.configure_with(path, hide, "")
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per config field"
    )]
    fn configure_with(
        &mut self,
        path: &Path,
        hide: bool,
        heading: &str,
    ) -> &mut Self {
        self.config = json!({
            "path": path.to_str().expect("utf8"),
            "glyph": "note",
            "hide_when_empty": hide,
            "heading": heading,
        });
        self
    }

    fn call(&mut self, event: &str, payload: Value) -> Vec<Value> {
        self.sequence = self.sequence.saturating_add(1);
        let request = json!({
            "boot": self.boot,
            "entry": "widget",
            "event": event,
            "payload": payload,
            "config": self.config,
            "state": self.state,
            "host": host(),
        });
        let name = format!("{:012}", self.sequence);
        let target = self.run_dir.join(format!("{name}.json"));
        let temporary = self.run_dir.join(format!("{name}.pending"));
        fs::write(&temporary, request.to_string()).expect("request");
        fs::rename(&temporary, &target).expect("rename");

        let mut ops = Vec::new();
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(5))
                .expect("line");
            let value: Value = serde_json::from_str(&line).expect("json");
            if let Some(control) = value.get("control").and_then(Value::as_str)
            {
                match control {
                    "done" => return ops,
                    "error" => {
                        panic!("helper error: {}", value["message"]);
                    }
                    _ => continue,
                }
            }
            if value["op"] == json!("query") {
                self.answer(&value);
                continue;
            }
            ops.push(value);
        }
    }

    fn next_line(&self, timeout: Duration) -> Value {
        let line = self.lines.recv_timeout(timeout).expect("helper line");
        serde_json::from_str(&line).expect("json")
    }

    fn answer(&self, query: &Value) {
        let path = query["response"].as_str().expect("response path");
        fs::write(
            path,
            json!({ "ok": true, "value": self.response }).to_string(),
        )
        .expect("answer");
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn host() -> Value {
    json!({ "now_ms": NOW })
}

fn scratch(name: &str) -> PathBuf {
    let path =
        env::temp_dir().join(format!("inkbit-flow-{}-{name}", process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("scratch");
    path
}

fn note(root: &Path, text: &str) -> PathBuf {
    let path = root.join("note.md");
    fs::write(&path, text).expect("note");
    path
}

fn glyph(ops: &[Value]) -> Option<&Value> {
    ops.iter()
        .find(|op| op["op"] == json!("bar_render"))
        .map(|op| &op["tree"]["props"])
}

fn visible(ops: &[Value]) -> bool {
    ops.iter().any(|op| {
        op["op"] == json!("bar_visible") && op["visible"] == json!(true)
    })
}

#[test]
fn widget_shows_the_glyph_for_a_note_with_content() {
    let root = scratch("render");
    let path = note(&root, "hello\n");
    let mut helper = Helper::start(&root);
    helper.configure(&path, false);

    let ops = helper.call("render", json!({ "source": "load" }));

    let props = glyph(&ops).expect("glyph");
    assert_eq!(props["name"], json!("note"));
    assert_eq!(props["color"], json!("primary"));
    assert!(visible(&ops));

    let again = helper.call("render", json!({ "source": "update" }));
    assert_eq!(again, Vec::<Value>::new());
}

#[test]
fn widget_dims_an_empty_note() {
    let root = scratch("empty");
    let path = note(&root, "\n   \n");
    let mut helper = Helper::start(&root);
    helper.configure(&path, false);

    let ops = helper.call("render", json!({ "source": "load" }));

    assert_eq!(
        glyph(&ops).expect("glyph")["color"],
        json!("on_surface_variant")
    );
    assert!(visible(&ops));
}

#[test]
fn widget_hides_an_empty_note_when_configured() {
    let root = scratch("hidden");
    let path = note(&root, "");
    let mut helper = Helper::start(&root);
    helper.configure(&path, true);

    let ops = helper.call("render", json!({ "source": "load" }));

    assert!(!visible(&ops));
    assert!(glyph(&ops).is_none());
}

#[test]
fn widget_hides_without_a_path() {
    let root = scratch("no-path");
    let mut helper = Helper::start(&root);

    let ops = helper.call("render", json!({ "source": "load" }));

    assert!(!visible(&ops));
}

#[test]
fn widget_reports_a_missing_heading() {
    let root = scratch("heading");
    let path = note(&root, "## Other\nx\n");
    let mut helper = Helper::start(&root);
    helper.configure_with(&path, false, "Todo");

    let ops = helper.call("render", json!({ "source": "load" }));

    assert_eq!(glyph(&ops).expect("glyph")["color"], json!("error"));
}

#[test]
fn widget_redraws_when_the_config_changes() {
    let root = scratch("config");
    let first = note(&root, "hello\n");
    let second = root.join("other.md");
    fs::write(&second, "hello\n").expect("second");
    let mut helper = Helper::start(&root);
    helper.configure(&first, false);

    let ops = helper.call("render", json!({ "source": "load" }));
    assert_eq!(glyph(&ops).expect("glyph")["color"], json!("primary"));

    helper.configure(&second, false);
    let change = helper.call("config_changed", json!({}));
    assert_ne!(change, Vec::<Value>::new());
}

#[test]
fn widget_ignores_unhandled_events() {
    let root = scratch("events");
    let mut helper = Helper::start(&root);

    assert_eq!(
        helper.call("scroll", json!({ "steps": 1 })),
        Vec::<Value>::new()
    );
}

#[test]
fn widget_opens_the_note_with_xdg_open() {
    let root = scratch("open");
    let path = note(&root, "hello\n");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).expect("bin");
    let marker = root.join("opened");
    let script = bin.join("xdg-open");
    fs::write(
        &script,
        format!("#!/bin/sh\nprintf '%s' \"$1\" > '{}'\n", marker.display()),
    )
    .expect("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let mut helper = Helper::start_with(&root, Some(&bin));
    helper.configure(&path, false);
    let _ = helper.call("render", json!({}));

    let ops = helper.call("click", json!({}));

    assert_eq!(ops, Vec::<Value>::new());
    let mut opened = false;
    for _ in 0..100 {
        if marker.exists() {
            opened = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(opened);
    assert_eq!(
        fs::read_to_string(&marker).expect("marker"),
        path.to_str().expect("utf8")
    );
}

#[test]
fn a_note_write_ticks_the_host() {
    let root = scratch("tick");
    let path = note(&root, "");
    let mut helper = Helper::start(&root);
    helper.configure(&path, false);
    let _ = helper.call("render", json!({}));

    fs::write(&path, "hello\n").expect("write");

    let tick = helper.next_line(Duration::from_secs(3));
    assert_eq!(tick["op"], json!("state_set"));
    assert_eq!(tick["key"], json!("inkbit.state"));
}
