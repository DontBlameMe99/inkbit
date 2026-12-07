//! The watched note: which headings it has, and whether it holds content.
//!
//! Two dialects have pickable headings: Markdown (`#`, `##`) and Typst (`=`,
//! `==`). Everything else is watched as a whole file, with no heading mode.
//! A heading ends the section it belongs to when one of the same or a higher
//! level follows, so nested subheadings stay part of their parent.

use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The note's dialect, read from its extension.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Markdown,
    Typst,
    Plain,
}

impl Kind {
    /// The dialect for `path`. Only `.md`, `.markdown`, and `.typ` are markup.
    #[must_use]
    pub fn of(path: &Path) -> Self {
        let extension = path.extension().and_then(|value| value.to_str());
        match extension {
            Some(value) if value.eq_ignore_ascii_case("md") => Self::Markdown,
            Some(value) if value.eq_ignore_ascii_case("markdown") => {
                Self::Markdown
            }
            Some(value) if value.eq_ignore_ascii_case("typ") => Self::Typst,
            Some(_) | None => Self::Plain,
        }
    }

    /// Whether a section can be picked in this dialect.
    #[must_use]
    pub const fn markup(self) -> bool {
        matches!(self, Self::Markdown | Self::Typst)
    }
}

/// What the widget needs to draw.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum State {
    /// No path is configured, so there is nothing to watch.
    Unset,
    /// The watched file, or the watched section, holds no text.
    Empty,
    /// There is text to show.
    Content,
    /// The note cannot be read, or the watched heading is not there.
    Problem(Problem),
}

/// The reason a note shows the error color.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Problem {
    MissingFile,
    MissingHeading,
    NotAbsolute,
    Unreadable,
}

/// The configured path, before any file access.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Target {
    None,
    Path(PathBuf),
    NotAbsolute(String),
}

/// Resolves the configured path. `~/` is expanded, anything else must be
/// absolute, because the helper's working directory is not the user's home.
#[must_use]
pub fn resolve(raw: &str) -> Target {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Target::None;
    }
    let home = env::var_os("HOME");
    if trimmed == "~" {
        return home.map_or_else(
            || Target::NotAbsolute(trimmed.to_owned()),
            |value| Target::Path(PathBuf::from(value)),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home.map_or_else(
            || Target::NotAbsolute(trimmed.to_owned()),
            |value| Target::Path(Path::new(&value).join(rest)),
        );
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        Target::Path(path)
    } else {
        Target::NotAbsolute(trimmed.to_owned())
    }
}

/// Reads `path` and reports its state under `section`.
#[must_use]
pub fn read(path: &Path, section: Option<&str>) -> State {
    match fs::read_to_string(path) {
        Ok(text) => presence(&text, Kind::of(path), section),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            State::Problem(Problem::MissingFile)
        }
        Err(_) => State::Problem(Problem::Unreadable),
    }
}

/// Reports whether `text` holds content, optionally only under `section`.
#[must_use]
pub fn presence(text: &str, kind: Kind, section: Option<&str>) -> State {
    let Some(name) = section.map(str::trim).filter(|value| !value.is_empty())
    else {
        return if has_text(text) {
            State::Content
        } else {
            State::Empty
        };
    };
    if !kind.markup() {
        return State::Problem(Problem::MissingHeading);
    }
    section_state(text, kind, name)
}

fn has_text(text: &str) -> bool {
    text.lines().any(|line| !line.trim().is_empty())
}

#[expect(
    clippy::excessive_nesting,
    reason = "one pass over lines with a fence and a section state"
)]
fn section_state(text: &str, kind: Kind, name: &str) -> State {
    let mut in_fence = false;
    let mut level = None;
    let mut content = false;
    for line in text.lines() {
        if is_fence(line) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            content = content || (level.is_some() && !line.trim().is_empty());
            continue;
        }
        if let Some((depth, title)) = parse_heading(line, kind) {
            if level.is_some_and(|target| depth <= target) {
                return if content {
                    State::Content
                } else {
                    State::Empty
                };
            }
            if level.is_none() && same_heading(&title, name) {
                level = Some(depth);
            }
            continue;
        }
        if level.is_some() && !line.trim().is_empty() {
            content = true;
        }
    }
    match level {
        Some(_) if content => State::Content,
        Some(_) => State::Empty,
        None => State::Problem(Problem::MissingHeading),
    }
}

fn same_heading(left: &str, right: &str) -> bool {
    left.trim().to_lowercase() == right.trim().to_lowercase()
}

/// Turns a heading setting into the text to match. A Markdown or Typst marker
/// prefix is dropped when a space follows it, so `## Todo` and `= Later` work.
#[must_use]
pub fn normalize_section(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let marker = trimmed
        .chars()
        .take_while(|value| *value == '#' || *value == '=')
        .count();
    let text = match trimmed.get(marker..) {
        Some(after) if starts_with_space(after) => after.trim(),
        Some(_) | None => trimmed,
    };
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

fn is_fence(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

fn parse_heading(line: &str, kind: Kind) -> Option<(usize, String)> {
    match kind {
        Kind::Markdown => markdown_heading(line),
        Kind::Typst => typst_heading(line),
        Kind::Plain => None,
    }
}

fn markdown_heading(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len().saturating_sub(trimmed.len());
    if indent > 3 {
        return None;
    }
    let depth = trimmed.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&depth) {
        return None;
    }
    let after = trimmed.get(depth..)?;
    if !starts_with_space(after) {
        return None;
    }
    let text = strip_closing_hashes(after.trim());
    if text.is_empty() {
        return None;
    }
    Some((depth, text.to_owned()))
}

fn typst_heading(line: &str) -> Option<(usize, String)> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    let depth = line.bytes().take_while(|byte| *byte == b'=').count();
    if !(1..=6).contains(&depth) {
        return None;
    }
    let after = line.get(depth..)?;
    if !starts_with_space(after) {
        return None;
    }
    let text = after.trim();
    if text.is_empty() {
        return None;
    }
    Some((depth, text.to_owned()))
}

fn starts_with_space(text: &str) -> bool {
    text.starts_with(' ') || text.starts_with('\t')
}

fn strip_closing_hashes(text: &str) -> &str {
    let trimmed = text.trim_end_matches('#');
    if trimmed.len() == text.len() {
        return text;
    }
    let Some(before) = text.get(..trimmed.len()) else {
        return text;
    };
    if before.is_empty() || before.ends_with(char::is_whitespace) {
        before.trim_end()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heading_setting_drops_its_marker() {
        assert_eq!(normalize_section("  ## Todo  "), Some("Todo".to_owned()));
        assert_eq!(normalize_section("= Later"), Some("Later".to_owned()));
        assert_eq!(normalize_section("#hashtag"), Some("#hashtag".to_owned()));
        assert_eq!(normalize_section("   "), None);
    }
    #[test]
    fn plain_files_have_no_headings() {
        assert_eq!(
            presence("# Title\n", Kind::Plain, Some("Title")),
            State::Problem(Problem::MissingHeading)
        );
    }

    #[test]
    fn section_runs_until_the_next_heading_of_the_same_level() {
        let text = "## Todo\n\ntext\n\n### Nested\n\nmore\n\n## Later\nx\n";
        assert_eq!(
            presence(text, Kind::Markdown, Some("Todo")),
            State::Content
        );
        assert_eq!(
            presence(text, Kind::Markdown, Some("Nested")),
            State::Content
        );
    }

    #[test]
    fn an_empty_section_is_empty() {
        let text = "## Todo\n\n## Later\nx\n";
        assert_eq!(presence(text, Kind::Markdown, Some("Todo")), State::Empty);
    }

    #[test]
    fn a_heading_alone_does_not_count_as_content() {
        let text = "## Todo\n### Nested\n";
        assert_eq!(presence(text, Kind::Markdown, Some("Todo")), State::Empty);
    }

    #[test]
    fn a_missing_heading_is_a_problem() {
        let text = "## Other\nx\n";
        assert_eq!(
            presence(text, Kind::Markdown, Some("Todo")),
            State::Problem(Problem::MissingHeading)
        );
    }

    #[test]
    fn matching_ignores_case_and_space() {
        let text = "##  Todo \nx\n";
        assert_eq!(
            presence(text, Kind::Markdown, Some(" todo ")),
            State::Content
        );
    }

    #[test]
    fn whole_file_content_ignores_blank_lines() {
        assert_eq!(presence(" \n\t\n", Kind::Plain, None), State::Empty);
        assert_eq!(presence("x\n", Kind::Plain, None), State::Content);
    }

    #[test]
    fn resolve_expands_home_and_rejects_relative_paths() {
        assert_eq!(resolve("   "), Target::None);
        assert_eq!(
            resolve("notes.md"),
            Target::NotAbsolute("notes.md".to_owned())
        );
        assert!(matches!(resolve("/tmp/note.md"), Target::Path(_)));
    }
}
