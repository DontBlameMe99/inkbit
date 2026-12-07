//! End-to-end test of the built plugin: the same spool protocol, entry
//! dispatch, and config channel the Noctalia bridge uses.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Lines};
use std::path::{Path, PathBuf};
use std::process::{self, Child, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

const NOW: i64 = 1_800_000_000_000;
const TEXT: &str = "Hello from Inkbit";

struct Helper {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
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
        let data = root.join("data");
        let spool = root.join("spool");
        fs::create_dir_all(&data).expect("data dir");
        fs::create_dir_all(&spool).expect("spool dir");
        let mut child = Command::new(env!("CARGO_BIN_EXE_inkbit"))
            .arg("serve")
            .arg(&data)
            .arg(&spool)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("helper");
        let mut lines =
            BufReader::new(child.stdout.take().expect("stdout")).lines();
        let ready: Value = loop {
            let line = lines.next().expect("ready line").expect("line");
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
            config: config(TEXT),
            state: json!({}),
            sequence: 0,
            response: json!({}),
        }
    }

    fn configure(&mut self, text: &str) -> &mut Self {
        self.config = config(text);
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
            let line = self.lines.next().expect("line").expect("read");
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

fn config(text: &str) -> Value {
    json!({ "text": text })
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

fn rendered(ops: &[Value]) -> Option<&Value> {
    ops.iter().find(|op| op["op"] == json!("bar_text"))
}

#[test]
fn widget_renders_the_configured_text_once() {
    let root = scratch("render");
    let mut helper = Helper::start(&root);

    let ops = helper.call("render", json!({ "source": "load" }));
    assert_eq!(
        rendered(&ops),
        Some(&json!({ "op": "bar_text", "text": TEXT }))
    );

    let again = helper.call("render", json!({ "source": "update" }));
    assert_eq!(again, Vec::<Value>::new());
}

#[test]
fn widget_redraws_when_the_config_changes() {
    let root = scratch("config");
    let mut helper = Helper::start(&root);

    let ops = helper.call("render", json!({ "source": "load" }));
    assert_eq!(rendered(&ops).expect("text")["text"], json!(TEXT));

    helper.configure("Changed");
    let change = helper.call("config_changed", json!({}));
    assert_eq!(rendered(&change).expect("text")["text"], json!("Changed"));
}

#[test]
fn widget_ignores_unhandled_events() {
    let root = scratch("events");
    let mut helper = Helper::start(&root);

    assert_eq!(helper.call("click", json!({})), Vec::<Value>::new());
    assert_eq!(
        helper.call("scroll", json!({ "steps": 1 })),
        Vec::<Value>::new()
    );
}
