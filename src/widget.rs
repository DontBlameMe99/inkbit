//! Inkbit bar widget: the note's glyph, colored by the note's state.
//!
//! The bar only redraws when the note's state changed. A click opens the note
//! with `xdg-open`. The watched heading comes from the widget settings, so a
//! change arrives as a normal config event and the state tick stays the only
//! push path from the watcher.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;

use noctalia_rs::{Context, Op, Result, ui};
use serde_json::{Value, json};

use crate::lock;
use crate::note::{self, Kind, Problem, State, TargetRef};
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
    reason = "watch_failed and hide_empty say different things about the bar"
)]
#[derive(Eq, PartialEq)]
struct Drawn {
    state: State,
    glyph: String,
    heading: Option<String>,
    color: String,
    watch_failed: bool,
    source: String,
    hide_empty: bool,
}

static DRAWN: Mutex<Option<(Drawn, u64)>> = Mutex::new(None);

/// Handles one widget event.
///
/// # Errors
/// The signature matches the entry contract; this handler does not fail.
pub fn update(ctx: &Context) -> Result<Vec<Op>> {
    match ctx.event.as_str() {
        "click" => Ok(open_note(ctx)),
        "render" => Ok(render(ctx, false)),
        // Lifecycle events can drop the bar node host-side, so redraw in full
        // even when the cached draw still matches.
        "enable" | "open" | "outputs_changed" | "refresh"
        | "config_changed" => Ok(render(ctx, true)),
        "close" | "exit" => {
            reset();
            Ok(Vec::new())
        }
        _ => Ok(Vec::new()),
    }
}

fn open_note(ctx: &Context) -> Vec<Op> {
    let raw = ctx.config_str("path").unwrap_or_default();
    let command = ctx.config_str("open_command").unwrap_or_default();
    let target = note::resolve_ref(&raw);
    if let Some(path) = target.path() {
        return if launch(&command, path) {
            Vec::new()
        } else {
            vec![Op::log_static("inkbit: could not run the open command")]
        };
    }
    if matches!(target, TargetRef::NotAbsolute(_)) {
        vec![Op::log_static("inkbit: the note path must be absolute")]
    } else {
        Vec::new()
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
    let raw_cow = ctx.config_str("path").unwrap_or_default();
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
        // Rearm the timer without redrawing. `unchanged` only holds while
        // watching, so the idle interval is the one to rearm.
        return vec![Op::set_interval(IDLE_INTERVAL_MS)];
    }

    let target = note::resolve_ref(raw);
    let (state, watch_failed, generation) = observe(&target, heading);
    let source = raw.trim();
    let mut cache = lock(&DRAWN);
    // Compare borrowed values first, so a tick that changed nothing about
    // the frame allocates no `Drawn` to throw away.
    if !force
        && cache.as_ref().is_some_and(|(cached, _)| {
            cached.state == state
                && cached.glyph == glyph
                && cached.heading.as_deref() == heading
                && cached.watch_failed == watch_failed
                && cached.source == source
                && cached.hide_empty == hide_empty
                && color_matches(ctx, &cached.color, state)
        })
    {
        if let Some((_, cached_generation)) = cache.as_mut() {
            *cached_generation = generation;
        }
        let interval = if watch_failed {
            RETRY_INTERVAL_MS
        } else {
            IDLE_INTERVAL_MS
        };
        return vec![Op::set_interval(interval)];
    }
    let drawn = Drawn {
        state,
        glyph: glyph.to_owned(),
        heading: heading.map(str::to_owned),
        color: state_color(ctx, state),
        watch_failed,
        source: source.to_owned(),
        hide_empty,
    };
    let interval = if drawn.watch_failed {
        RETRY_INTERVAL_MS
    } else {
        IDLE_INTERVAL_MS
    };
    let mut ops = vec![Op::set_interval(interval)];
    ops.extend(bar_ops(ctx, &drawn));
    if drawn.watch_failed {
        ops.push(Op::log_static("inkbit: could not watch the note"));
    }
    *cache = Some((drawn, generation));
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
    let Some(path) = target.path() else {
        watch::stop();
        let state = if matches!(target, TargetRef::NotAbsolute(_)) {
            State::Problem(Problem::NotAbsolute)
        } else {
            State::Unset
        };
        return (state, false, watch::generation());
    };
    let resolved = watch::configure(path, heading);
    let mut generation = watch::generation();
    watch::forget();
    // Read the resolved path so this read shares the fingerprint cache
    // entry the watcher settle read used.
    let read_path = resolved.as_deref().unwrap_or(path);
    let mut state = note::read_with_kind(read_path, Kind::of(path), heading);
    let mut attempts = 0_usize;
    while watch::generation() != generation && attempts < 3 {
        attempts = attempts.saturating_add(1);
        generation = watch::generation();
        state = note::read_with_kind(read_path, Kind::of(path), heading);
    }
    let _ = watch::remember(state);
    (state, resolved.is_none(), generation)
}
/// Whether the last drawn frame still matches this render, checked against
/// borrowed config values so an unchanged render allocates nothing. The
/// watch generation covers file changes, so no disk access happens here.
fn unchanged(
    ctx: &Context,
    source: &str,
    glyph: &str,
    heading: Option<&str>,
    hide_empty: bool,
) -> bool {
    let cache = lock(&DRAWN);
    let Some((drawn, generation)) = cache.as_ref() else {
        return false;
    };
    !drawn.watch_failed
        && *generation == watch::generation()
        && drawn.hide_empty == hide_empty
        && drawn.glyph == glyph
        && drawn.heading.as_deref() == heading
        && drawn.source == source
        && color_matches(ctx, &drawn.color, drawn.state)
}

fn color_matches(ctx: &Context, color: &str, state: State) -> bool {
    let (key, fallback) = state_color_key(state);
    let configured = ctx.config_str(key);
    configured
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback)
        == color
}
fn bar_ops(ctx: &Context, drawn: &Drawn) -> Vec<Op> {
    let visible = match drawn.state {
        State::Unset => false,
        State::Empty => !drawn.hide_empty,
        State::Content | State::Problem(_) => true,
    };
    if !visible {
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
            "color": drawn.color,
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

fn setting_or(ctx: &Context, key: &str, fallback: &str) -> String {
    ctx.config_str(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

const fn state_color_key(state: State) -> (&'static str, &'static str) {
    match state {
        State::Content => ("content_color", "primary"),
        State::Empty | State::Unset => ("empty_color", "on_surface_variant"),
        State::Problem(_) => ("error_color", "error"),
    }
}

fn state_color(ctx: &Context, state: State) -> String {
    let (key, fallback) = state_color_key(state);
    setting_or(ctx, key, fallback)
}

fn tooltip(ctx: &Context, drawn: &Drawn) -> Value {
    let mut rows = Vec::new();
    let mut row = |key: String, value: String| {
        rows.push(json!({ "key": key, "value": value }));
    };
    let target = note::resolve_ref(&drawn.source);
    let file_name = target_file_name(&target);
    if !file_name.is_empty() {
        row(file_name, ctx.tr(status_key(drawn.state), &[]));
    }
    if let Some(heading) = &drawn.heading {
        row(ctx.tr("tooltip.heading", &[]), heading.clone());
    }
    row(ctx.tr("tooltip.click", &[]), ctx.tr("tooltip.open", &[]));
    json!(rows)
}

const fn status_key(state: State) -> &'static str {
    match state {
        State::Content => "tooltip.content",
        State::Empty | State::Unset => "tooltip.empty",
        State::Problem(problem) => match problem {
            Problem::MissingFile => "tooltip.missing_file",
            Problem::MissingHeading => "tooltip.missing_heading",
            Problem::NotAbsolute => "tooltip.not_absolute",
            Problem::Unreadable => "tooltip.unreadable",
        },
    }
}

fn target_file_name(target: &TargetRef<'_>) -> String {
    match target {
        TargetRef::None => String::new(),
        TargetRef::Path(_) | TargetRef::Owned(_) => {
            target.path().map_or_else(String::new, |path| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
        }
        TargetRef::NotAbsolute(raw) => (*raw).to_owned(),
    }
}

fn reset() {
    watch::stop();
    *lock(&DRAWN) = None;
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::MutexGuard;

    use noctalia_rs::Value;

    use super::*;
    use crate::test_context;
    use crate::translations::TRANSLATIONS;

    fn fresh() -> (MutexGuard<'static, ()>, PathBuf) {
        let guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        (guard, directory)
    }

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

    fn has_interval(ops: &[Op], ms: u64) -> bool {
        ops.iter().any(
            |op| matches!(op, Op::SetInterval { ms: found } if *found == ms),
        )
    }

    #[test]
    fn states_show_their_color_and_visibility() {
        let (_guard, directory) = fresh();
        let content = note(&directory, "note.md", "hello\n");

        reset();
        let ops = update(&context(&content, false)).expect("render");
        let props = glyph(&ops).expect("glyph");
        assert_eq!(props["name"], json!("note"));
        assert_eq!(props["color"], json!("primary"));
        assert!(visible(&ops));
        assert!(has_interval(&ops, IDLE_INTERVAL_MS));
        let text = serde_json::to_value(&ops).expect("ops").to_string();
        assert!(text.contains("Has content"));
        assert!(text.contains("Open note"));

        reset();
        let sections =
            note(&directory, "sections.md", "## Todo\nbuy\n## Later\nlater\n");
        let ops =
            update(&context_with(&sections, false, "Todo")).expect("heading");
        assert!(!ops.is_empty());
        let text = serde_json::to_value(&ops).expect("ops").to_string();
        assert!(text.contains("Todo"));

        reset();
        let ctx = test_context::context(
            "render",
            json!({
                "path": content.to_str().expect("utf8"),
                "glyph": "note",
                "hide_when_empty": false,
                "heading": "",
                "content_color": "secondary",
            }),
        );
        let ops = update(&ctx).expect("render");
        assert_eq!(glyph(&ops).expect("glyph")["color"], json!("secondary"));

        reset();
        let empty = note(&directory, "empty.md", "\n  \n");
        let ops = update(&context(&empty, false)).expect("render");
        assert_eq!(
            glyph(&ops).expect("glyph")["color"],
            json!("on_surface_variant")
        );
        assert!(visible(&ops));

        reset();
        let blank = note(&directory, "blank.md", "");
        let ops = update(&context(&blank, true)).expect("render");
        assert!(!visible(&ops));
        assert!(glyph(&ops).is_none());

        reset();
        let other = note(&directory, "other.md", "## Other\nx\n");
        let ctx = context_with(&other, false, "Todo");
        let ops = update(&ctx).expect("render");
        assert_eq!(glyph(&ops).expect("glyph")["color"], json!("error"));

        reset();
        let ctx = test_context::context("render", json!({}));
        let ops = update(&ctx).expect("render");
        assert!(!visible(&ops));
    }

    #[test]
    fn an_unchanged_render_is_quiet_and_a_config_change_is_not() {
        let (_guard, directory) = fresh();
        let path = note(&directory, "note.md", "hello\n");
        let config = json!({
            "path": path.to_str().expect("utf8"),
            "glyph": "note",
            "hide_when_empty": false,
            "heading": "",
        });
        let ctx = test_context::context("render", config.clone());
        let first = update(&ctx).expect("render");
        assert!(glyph(&first).is_some());
        let second = update(&ctx).expect("render");
        assert!(glyph(&second).is_none());
        assert!(has_interval(&second, IDLE_INTERVAL_MS));
        let forced = test_context::context("config_changed", config);
        let forced_ops = update(&forced).expect("render");
        assert!(glyph(&forced_ops).is_some());
    }

    #[test]
    fn every_status_key_has_a_translation() {
        let states = [
            State::Unset,
            State::Empty,
            State::Content,
            State::Problem(Problem::MissingFile),
            State::Problem(Problem::MissingHeading),
            State::Problem(Problem::NotAbsolute),
            State::Problem(Problem::Unreadable),
        ];
        for state in states {
            let key = status_key(state);
            assert!(
                TRANSLATIONS.iter().any(|(known, _)| *known == key),
                "{key}"
            );
        }
        for key in ["tooltip.heading", "tooltip.click", "tooltip.open"] {
            assert!(
                TRANSLATIONS.iter().any(|(known, _)| *known == key),
                "{key}"
            );
        }
    }

    #[test]
    fn close_forgets_the_draw_and_open_redraws() {
        let _guard = test_context::lock();
        reset();
        let directory = test_context::temp_dir();
        let path = note(&directory, "note.md", "hello\n");
        let config = json!({
            "path": path.to_str().expect("utf8"),
            "glyph": "note",
            "hide_when_empty": false,
            "heading": "",
        });
        let ctx = test_context::context("render", config.clone());
        assert!(glyph(&update(&ctx).expect("render")).is_some());
        let closed = test_context::context("close", config.clone());
        let _ = update(&closed).expect("close");
        assert!(
            glyph(&update(&ctx).expect("render")).is_some(),
            "the render after close redraws in full"
        );
        assert!(
            glyph(&update(&ctx).expect("render")).is_none(),
            "an unchanged render stays quiet"
        );
        let opened = test_context::context("open", config);
        assert!(
            glyph(&update(&opened).expect("open")).is_some(),
            "open redraws in full"
        );
    }

    #[test]
    fn a_failed_watch_retries_and_then_parks_at_the_idle_interval() {
        let (_guard, directory) = fresh();
        let path = directory.join("later/note.md");
        let ctx = context(&path, false);
        let first = update(&ctx).expect("render");
        assert!(has_interval(&first, RETRY_INTERVAL_MS));
        let parent = path.parent().expect("parent");
        fs::create_dir_all(parent).expect("note dir");
        fs::write(&path, "hello\n").expect("note");
        let second = update(&ctx).expect("render");
        assert!(glyph(&second).is_some());
        assert!(has_interval(&second, IDLE_INTERVAL_MS));
    }
}
