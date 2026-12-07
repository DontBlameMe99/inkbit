mod emit;
mod note;
mod sync;
#[cfg(test)]
mod test_context;
mod translations;
mod watch;
pub mod widget;

use std::process::ExitCode;

use noctalia_rs::Plugin;

use self::translations::TRANSLATIONS;
use self::widget::update as widget;

include!(concat!(env!("OUT_DIR"), "/generated.rs"));

#[must_use]
pub fn build_plugin() -> Plugin {
    let mut plugin = plugin();
    for (key, value) in TRANSLATIONS {
        plugin = plugin.tr(*key, *value);
    }
    plugin.asset("README.md", include_bytes!("../assets/README.md"))
}

#[must_use = "the exit code must be returned to the caller"]
pub fn run() -> ExitCode {
    if let Some(code) = emit::run() {
        return code;
    }
    noctalia_rs::run(&build_plugin())
}
