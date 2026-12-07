//! Inkbit bar widget. Renders the configured text in the bar.

use std::sync::Mutex;

use noctalia_rs::{Context, Op, Result};

use crate::sync::lock;

static WIDGET: Mutex<Option<String>> = Mutex::new(None);

/// Handles one widget event.
///
/// # Errors
/// The signature matches the entry contract; this handler does not fail.
pub fn update(ctx: &Context) -> Result<Vec<Op>> {
    match ctx.event.as_str() {
        "render" | "config_changed" | "enable" => Ok(render(ctx)),
        "exit" => {
            *lock(&WIDGET) = None;
            Ok(Vec::new())
        }
        _ => Ok(Vec::new()),
    }
}

fn render(ctx: &Context) -> Vec<Op> {
    let text = ctx.config_str("text").unwrap_or_default().into_owned();
    let mut current = lock(&WIDGET);
    if current.as_deref() == Some(text.as_str()) {
        return Vec::new();
    }
    *current = Some(text.clone());
    vec![Op::BarText { text }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_context;
    use serde_json::json;

    #[test]
    fn render_emits_text_once_and_exit_resets() {
        let ctx = test_context::context(
            "render",
            json!({ "text": "Hello" }),
            json!({}),
            json!({}),
        );

        let ops = update(&ctx).expect("render");
        assert_eq!(
            serde_json::to_value(&ops).expect("ops"),
            json!([{ "op": "bar_text", "text": "Hello" }])
        );
        assert_eq!(
            serde_json::to_value(update(&ctx).expect("render")).expect("ops"),
            json!([])
        );

        let exit =
            test_context::context("exit", json!({}), json!({}), json!({}));
        assert_eq!(
            serde_json::to_value(update(&exit).expect("exit")).expect("ops"),
            json!([])
        );
        assert_eq!(
            serde_json::to_value(update(&ctx).expect("render")).expect("ops"),
            json!([{ "op": "bar_text", "text": "Hello" }])
        );
    }
}
