//! Inkbit bar widget: the note's glyph, colored by the note's state.
//!
//! The bar only redraws when the note's state changed. A click opens the note
//! with `xdg-open`. The watched heading comes from the widget settings, so a
//! change arrives as a normal config event and the state tick stays the only
//! push path from the watcher.

use std::borrow::Cow;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;

use noctalia_rs::{Context, Op, Result, ui};
use serde_json::{Value, json};

use crate::note::{self, Problem, State, Target, TargetRef};
use crate::sync::lock;
use crate::watch;

const DEFAULT_GLYPH: &str = "note";
const GLYPH_SIZE: u32 = 16;
/// The host starts a 250ms update timer for every widget that defines
/// `update()`. Nothing here polls, so the timer is parked at a day.
const IDLE_INTERVAL_MS: u64 = 86_400_000;
/// A failed watch gets no events, so the parked timer becomes a slow retry that
/// lands on the normal render path and installs the watch again.
const RETRY_INTERVAL_MS: u64 = 30_000;

#[expect(
    clippy::struct_excessive_bools,
    reason = "shown and watched say different things about the bar"
)]
#[derive(Clone, Debug, Eq, PartialEq)]
struct Drawn {
    state: State,
    glyph: String,
    visible: bool,
    heading: Option<String>,
    name: String,
    role: String,
    watching: bool,
    source: String,
    hide_empty: bool,
    generation: u64,
}

static DRAWN: Mutex<Option<Drawn>> = Mutex::new(None);

/// Handles one widget event.
///
/// # Errors
/// The signature matches the entry contract; this handler does not fail.
pub fn update(ctx: &Context) -> Result<Vec<Op>> {
    match ctx.event.as_str() {
        "click" => Ok(open_note(ctx)),
        "render" | "enable" => Ok(render(ctx, false)),
        "config_changed" => Ok(render(ctx, true)),
        "exit" => {
            watch::stop();
            *lock(&DRAWN) = None;
            Ok(Vec::new())
        }
        _ => Ok(Vec::new()),
    }
}

fn open_note(ctx: &Context) -> Vec<Op> {
    let raw = ctx.config_str("path").unwrap_or_default();
    let command = ctx.config_str("open_command").unwrap_or_default();
    match note::resolve(&raw) {
        Target::Path(path) => {
            if launch(&command, &path) {
                Vec::new()
            } else {
                vec![Op::log_static("inkbit: could not run the open command")]
            }
        }
        Target::None => Vec::new(),
        Target::NotAbsolute(_) => {
            vec![Op::log_static("inkbit: the note path must be absolute")]
        }
    }
}

fn opener(command: &str, path: &Path) -> Command {
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or("xdg-open");
    let mut process = Command::new(program);
    process.args(words);
    process.arg(path);
    process
}

fn launch(command: &str, path: &Path) -> bool {
    let Ok(mut child) = opener(command, path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let _ = thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

fn render(ctx: &Context, force: bool) -> Vec<Op> {
    let raw_cow = ctx.config_str("path").unwrap_or(Cow::Borrowed(""));
    let raw = &raw_cow;
    let glyph_cow = ctx.config_str("glyph");
    let glyph = glyph_cow
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_GLYPH);
    let hide_empty = ctx.config_bool("hide_when_empty", false);
    let heading_cow = ctx.config_str("heading");
    let heading = heading_cow.as_deref().and_then(note::normalized_section);

    if !force && unchanged(ctx, raw.trim(), glyph, heading, hide_empty) {
        return Vec::new();
    }

    let target = note::resolve_ref(raw);
    let (state, watch_failed, generation) = observe(&target, heading);
    let visible = match &state {
        State::Unset => false,
        State::Empty => !hide_empty,
        State::Content | State::Problem(_) => true,
    };
    let drawn = Drawn {
        state,
        glyph: glyph.to_owned(),
        visible,
        heading: heading.map(str::to_owned),
        name: target_name(&target),
        role: state_role(ctx, state),
        watching: !watch_failed,
        source: raw.trim().to_owned(),
        hide_empty,
        generation,
    };

    let mut cache = lock(&DRAWN);
    if !force && cache.as_ref().is_some_and(|cached| same(cached, &drawn)) {
        if let Some(cached) = cache.as_mut() {
            cached.generation = drawn.generation;
        }
        return Vec::new();
    }
    let interval = if drawn.watching {
        IDLE_INTERVAL_MS
    } else {
        RETRY_INTERVAL_MS
    };
    let mut ops = vec![Op::SetInterval { ms: interval }];
    ops.extend(bar_ops(ctx, &drawn));
    if !drawn.watching {
        ops.push(Op::log_static("inkbit: could not watch the note"));
    }
    *cache = Some(drawn);
    ops
}

/// Reads the note and returns its state, whether watching failed, and the
/// watch generation sampled before the read. Sampling before the read means
/// a write that lands during the read advances the generation past the
/// returned value, so the frame is never stamped current over a stale read.
fn observe(
    target: &TargetRef<'_>,
    heading: Option<&str>,
) -> (State, bool, u64) {
    match target {
        TargetRef::None => {
            watch::stop();
            (State::Unset, false, watch::generation())
        }
        TargetRef::NotAbsolute(_) => {
            watch::stop();
            (
                State::Problem(Problem::NotAbsolute),
                false,
                watch::generation(),
            )
        }
        TargetRef::Path(_) | TargetRef::Owned(_) => {
            let Some(path) = target.path() else {
                return (State::Unset, false, watch::generation());
            };
            let watching = watch::configure(path, heading);
            let generation = watch::generation();
            let state = note::read(path, heading);
            let _ = watch::remember(state);
            (state, !watching, generation)
        }
    }
}

/// Whether the last drawn frame still matches this render, checked against
/// borrowed config values so an unchanged render allocates nothing. The
/// watch generation covers file changes, so no disk access happens here.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per config value the frame shows"
)]
fn unchanged(
    ctx: &Context,
    source: &str,
    glyph: &str,
    heading: Option<&str>,
    hide_empty: bool,
) -> bool {
    let cache = lock(&DRAWN);
    let Some(drawn) = cache.as_ref() else {
        return false;
    };
    drawn.watching
        && drawn.generation == watch::generation()
        && drawn.hide_empty == hide_empty
        && drawn.glyph == glyph
        && drawn.heading.as_deref() == heading
        && drawn.source == source
        && role_matches(ctx, &drawn.role, drawn.state)
}

fn same(left: &Drawn, right: &Drawn) -> bool {
    left.state == right.state
        && left.glyph == right.glyph
        && left.visible == right.visible
        && left.heading == right.heading
        && left.name == right.name
        && left.role == right.role
        && left.watching == right.watching
        && left.source == right.source
        && left.hide_empty == right.hide_empty
}

fn role_matches(ctx: &Context, role: &str, state: State) -> bool {
    let (key, fallback) = match state {
        State::Content => ("content_color", "primary"),
        State::Empty | State::Unset => ("empty_color", "on_surface_variant"),
        State::Problem(_) => ("error_color", "error"),
    };
    let configured = ctx.config_str(key);
    let value = configured
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback);
    role == value
}

fn bar_ops(ctx: &Context, drawn: &Drawn) -> Vec<Op> {
    if !drawn.visible {
        return vec![
            Op::BarVisible { visible: false },
            Op::BarTooltip { value: Value::Null },
        ];
    }

    let tree = ui::node(
        "glyph",
        json!({
            "name": drawn.glyph,
            "size": GLYPH_SIZE,
            "color": drawn.role,
        }),
        Vec::new(),
    );
    vec![
        Op::BarVisible { visible: true },
        Op::BarRender { tree },
        Op::BarTooltip {
            value: tooltip(ctx, drawn),
        },
    ]
}

fn color(ctx: &Context, key: &str, fallback: &str) -> String {
    ctx.config_str(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

fn state_role(ctx: &Context, state: State) -> String {
    match state {
        State::Content => color(ctx, "content_color", "primary"),
        State::Empty | State::Unset => {
            color(ctx, "empty_color", "on_surface_variant")
        }
        State::Problem(_) => color(ctx, "error_color", "error"),
    }
}

fn tooltip(ctx: &Context, drawn: &Drawn) -> Value {
    let mut rows = Vec::new();
    if !drawn.name.is_empty() {
        rows.push(json!({
            "key": drawn.name,
            "value": ctx.tr(status_key(drawn.state), &[]),
        }));
    }
    if let Some(heading) = &drawn.heading {
        rows.push(json!({
            "key": ctx.tr("tooltip.heading", &[]),
            "value": heading,
        }));
    }
    rows.push(json!({
        "key": ctx.tr("tooltip.click", &[]),
        "value": ctx.tr("tooltip.open", &[]),
    }));
    json!(rows)
}

const fn status_key(state: State) -> &'static str {
    match state {
        State::Content => "tooltip.content",
        State::Empty | State::Unset => "tooltip.empty",
        State::Problem(problem) => problem_key(problem),
    }
}

const fn problem_key(problem: Problem) -> &'static str {
    match problem {
        Problem::MissingFile => "tooltip.missing_file",
        Problem::MissingHeading => "tooltip.missing_heading",
        Problem::NotAbsolute => "tooltip.not_absolute",
        Problem::Unreadable => "tooltip.unreadable",
    }
}

fn target_name(target: &TargetRef<'_>) -> String {
    match target {
        TargetRef::None => String::new(),
        TargetRef::Path(_) | TargetRef::Owned(_) => {
            target.path().map_or_else(String::new, |path| {
                path.file_name().map_or_else(
                    || path.to_string_lossy().into_owned(),
                    |name| name.to_string_lossy().into_owned(),
                )
            })
        }
        TargetRef::NotAbsolute(raw) => (*raw).to_owned(),
    }
}

#[cfg(test)]
pub fn reset() {
    *lock(&DRAWN) = None;
    watch::stop();
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};

    use noctalia_rs::Value;

    use super::*;
    use crate::test_context;

    fn note(directory: &Path, name: &str, text: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, text).expect("note");
        path
    }

    fn context(path: &Path, hide: bool) -> Context {
        context_with(path, hide, "")
    }

    fn context_with(path: &Path, hide: bool, heading: &str) -> Context {
        test_context::context(
            "render",
            json!({
                "path": path.to_str().expect("utf8"),
                "glyph": "note",
                "hide_when_empty": hide,
                "heading": heading,
            }),
            json!({}),
            json!({}),
        )
    }

    fn glyph(ops: &[Op]) -> Option<Value> {
        let value = serde_json::to_value(ops).expect("ops");
        value
            .as_array()?
            .iter()
            .find(|op| op["op"] == json!("bar_render"))
            .map(|op| op["tree"]["props"].clone())
    }

    fn visible(ops: &[Op]) -> bool {
        ops.iter()
            .any(|op| matches!(op, Op::BarVisible { visible: true }))
    }

    fn interval(ops: &[Op], ms: u64) -> bool {
        ops.iter().any(
            |op| matches!(op, Op::SetInterval { ms: value } if *value == ms),
        )
    }

    #[test]
    fn content_shows_the_glyph_in_primary() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "hello\n");

        let ops = update(&context(&path, false)).expect("render");

        let props = glyph(&ops).expect("glyph");
        assert_eq!(props["name"], json!("note"));
        assert_eq!(props["color"], json!("primary"));
        assert!(visible(&ops));
        assert!(ops.iter().any(|op| {
            matches!(op, Op::SetInterval { ms } if *ms == IDLE_INTERVAL_MS)
        }));
        reset();
    }

    #[test]
    fn an_empty_note_is_dimmed() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "\n  \n");

        let ops = update(&context(&path, false)).expect("render");

        assert_eq!(
            glyph(&ops).expect("glyph")["color"],
            json!("on_surface_variant")
        );
        assert!(visible(&ops));
        reset();
    }

    #[test]
    fn the_empty_note_can_be_hidden() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "");

        let ops = update(&context(&path, true)).expect("render");

        assert!(!visible(&ops));
        assert!(glyph(&ops).is_none());
        reset();
    }

    #[test]
    fn a_missing_heading_is_an_error() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "## Other\nx\n");
        let ctx = context_with(&path, false, "Todo");

        let ops = update(&ctx).expect("render");

        assert_eq!(glyph(&ops).expect("glyph")["color"], json!("error"));
        reset();
    }

    #[test]
    fn a_heading_with_content_is_primary() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.typ", "= Todo\n\nbuy milk\n");
        let ctx = context_with(&path, false, "Todo");

        let ops = update(&ctx).expect("render");

        assert_eq!(glyph(&ops).expect("glyph")["color"], json!("primary"));
        reset();
    }

    #[test]
    fn changing_the_heading_redraws_an_unchanged_state() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "## Todo\nbuy\n");
        let ctx = context(&path, false);
        assert!(!update(&ctx).expect("first").is_empty());

        let change = context_with(&path, false, "Todo");
        let ops = update(&change).expect("heading");

        assert!(!ops.is_empty());
        let value = serde_json::to_value(&ops).expect("ops");
        let tooltip = value
            .as_array()
            .and_then(|ops| {
                ops.iter().find(|op| op["op"] == json!("bar_tooltip"))
            })
            .expect("tooltip");
        assert!(tooltip["value"].to_string().contains("Todo"));
        reset();
    }

    #[test]
    fn no_path_hides_the_widget() {
        let _guard = test_context::lock();
        reset();
        let ctx =
            test_context::context("render", json!({}), json!({}), json!({}));

        let ops = update(&ctx).expect("render");

        assert!(!visible(&ops));
        reset();
    }

    #[test]
    fn a_plain_render_is_quiet_and_a_config_change_is_not() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "hello\n");
        let ctx = context(&path, false);

        assert!(!update(&ctx).expect("first").is_empty());
        assert!(update(&ctx).expect("again").is_empty());

        let change = test_context::context_at(
            &ctx.data_dir,
            "config_changed",
            json!({}),
            ctx.config.clone(),
            json!({}),
            json!({}),
        );
        assert!(!update(&change).expect("config").is_empty());
        reset();
    }

    #[test]
    fn the_opener_appends_the_path() {
        let default = opener("", Path::new("/notes/todo.md"));
        assert_eq!(default.get_program(), OsStr::new("xdg-open"));
        assert_eq!(
            default.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("/notes/todo.md")]
        );

        let terminal = opener("kitty -e nvim", Path::new("/notes/todo.md"));
        assert_eq!(terminal.get_program(), OsStr::new("kitty"));
        assert_eq!(
            terminal.get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("-e"),
                OsStr::new("nvim"),
                OsStr::new("/notes/todo.md"),
            ]
        );
    }

    #[test]
    fn the_content_color_comes_from_the_settings() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "hello\n");
        let ctx = test_context::context(
            "render",
            json!({
                "path": path.to_str().expect("utf8"),
                "glyph": "note",
                "hide_when_empty": false,
                "heading": "",
                "content_color": "secondary",
                "empty_color": "tertiary",
                "error_color": "on_surface",
            }),
            json!({}),
            json!({}),
        );

        let ops = update(&ctx).expect("render");

        assert_eq!(glyph(&ops).expect("glyph")["color"], json!("secondary"));
        reset();
    }

    #[test]
    fn the_tooltip_lists_the_state_and_the_click() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "hello\n");

        let ops = update(&context(&path, false)).expect("render");

        let text = serde_json::to_value(&ops).expect("ops").to_string();
        assert!(text.contains("Has content"));
        assert!(text.contains("Open note"));
        reset();
    }

    #[test]
    fn a_failed_watch_retries_on_the_host_timer() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = directory.join("later/note.md");

        let ops = update(&context(&path, false)).expect("first render");
        assert!(interval(&ops, RETRY_INTERVAL_MS));

        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let ops = update(&context(&path, false)).expect("retry render");
        assert!(interval(&ops, IDLE_INTERVAL_MS));
        assert!(update(&context(&path, false)).expect("again").is_empty());
        reset();
    }
}
