//! The watched note: which headings it has, and whether it holds content.
//!
//! Two dialects have pickable headings: Markdown (`#`, `##`) and Typst (`=`,
//! `==`). Everything else is watched as a whole file, with no heading mode.
//! A heading ends the section it belongs to when one of the same or a higher
//! level follows, so nested subheadings stay part of their parent.

use std::cell::RefCell;
use std::env::var_os;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::from_utf8;
use std::sync::{Mutex, PoisonError};

use memchr::memchr;

/// The dialect for `path`. Only `.md`, `.markdown`, and `.typ` are markup.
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
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

/// The configured path, borrowed where the setting allows it.
/// The configured path, borrowed where the setting allows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TargetRef<'a> {
    None,
    Path(&'a Path),
    Owned(PathBuf),
    NotAbsolute(&'a str),
}

impl TargetRef<'_> {
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::None | Self::NotAbsolute(_) => None,
            Self::Path(path) => Some(path),
            Self::Owned(path) => Some(path.as_path()),
        }
    }
}

/// Resolves the configured path. `~/` is expanded, anything else must be
/// absolute, because the helper's working directory is not the user's home.
#[must_use]
pub fn resolve(raw: &str) -> Target {
    match resolve_ref(raw) {
        TargetRef::None => Target::None,
        TargetRef::Path(path) => Target::Path(path.to_path_buf()),
        TargetRef::Owned(path) => Target::Path(path),
        TargetRef::NotAbsolute(value) => Target::NotAbsolute(value.to_owned()),
    }
}

/// Resolves the configured path without allocating for an absolute path.
/// The `HOME` lookup runs only for `~` paths.
#[must_use]
pub fn resolve_ref(raw: &str) -> TargetRef<'_> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return TargetRef::None;
    }
    if trimmed == "~" {
        return var_os("HOME")
            .map_or(TargetRef::NotAbsolute(trimmed), |home| {
                TargetRef::Owned(PathBuf::from(home))
            });
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return var_os("HOME")
            .map_or(TargetRef::NotAbsolute(trimmed), |home| {
                TargetRef::Owned(Path::new(&home).join(rest))
            });
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        TargetRef::Path(path)
    } else {
        TargetRef::NotAbsolute(trimmed)
    }
}

/// Identity of a file's contents for the scan cache. A write changes the
/// size, the mtime, or the ctime at nanosecond resolution, and an atomic
/// save changes the inode, so equal fingerprints mean equal contents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Fingerprint {
    len: u64,
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl Fingerprint {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            mtime: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }
}

struct Cached {
    path: PathBuf,
    section: Option<String>,
    kind: Kind,
    fingerprint: Fingerprint,
    state: State,
}

static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per cache key part"
)]
fn cache_lookup(
    path: &Path,
    section: Option<&str>,
    kind: Kind,
    fingerprint: &Fingerprint,
) -> Option<State> {
    let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = cache.as_ref()?;
    if entry.path == path
        && entry.section.as_deref() == section
        && entry.kind == kind
        && entry.fingerprint == *fingerprint
    {
        Some(entry.state)
    } else {
        None
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per cache key part"
)]
fn cache_store(
    path: &Path,
    section: Option<&str>,
    kind: Kind,
    fingerprint: Fingerprint,
    state: State,
) {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    *cache = Some(Cached {
        path: path.to_path_buf(),
        section: section.map(str::to_owned),
        kind,
        fingerprint,
        state,
    });
}

/// Reads `path` and reports its state under `section`.
///
/// An unchanged file is answered from a fingerprint taken with `metadata`,
/// without opening or scanning it. The scan itself reads large chunks and
/// stops as soon as the answer cannot change any more.
#[must_use]
pub fn read(path: &Path, section: Option<&str>) -> State {
    let kind = Kind::of(path);
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            let fingerprint = Fingerprint::from_metadata(&metadata);
            if let Some(state) = cache_lookup(path, section, kind, &fingerprint)
            {
                return state;
            }
            let state = scan_file(path, section, kind);
            if !matches!(
                state,
                State::Problem(Problem::MissingFile | Problem::Unreadable)
            ) {
                cache_store(path, section, kind, fingerprint, state);
            }
            state
        }
        Ok(_) => State::Problem(Problem::Unreadable),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            State::Problem(Problem::MissingFile)
        }
        Err(_) => scan_file(path, section, kind),
    }
}

fn scan_file(path: &Path, section: Option<&str>, kind: Kind) -> State {
    SCRATCH.with(|cell| {
        let mut buffer = cell.borrow_mut();
        if buffer.len() < 65_536 {
            buffer.resize(65_536, 0);
        }
        scan_with_buffer(path, section, kind, &mut buffer)
    })
}

#[expect(clippy::too_many_arguments, reason = "one argument per scan input")]
fn scan_with_buffer(
    path: &Path,
    section: Option<&str>,
    kind: Kind,
    buffer: &mut [u8],
) -> State {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return State::Problem(Problem::MissingFile);
        }
        Err(_) => return State::Problem(Problem::Unreadable),
    };
    let mut scan = Scan::new(kind, section);
    let mut partial: Vec<u8> = Vec::new();
    let mut partial_ascii = true;
    let mut ascii_mode = true;
    loop {
        let count = match file.read(buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => return State::Problem(Problem::Unreadable),
        };
        let Some(chunk) = buffer.get(..count) else {
            return State::Problem(Problem::Unreadable);
        };
        match handle_chunk(
            &mut scan,
            &mut partial,
            &mut partial_ascii,
            &mut ascii_mode,
            chunk,
        ) {
            Ok(Some(state)) => return state,
            Ok(None) => {}
            Err(()) => return State::Problem(Problem::Unreadable),
        }
    }
    if !partial.is_empty() {
        match scan.line_bytes(&partial, partial_ascii) {
            Ok(Some(state)) => return state,
            Ok(None) => {}
            Err(()) => return State::Problem(Problem::Unreadable),
        }
    }
    scan.finish()
}

#[expect(clippy::too_many_arguments, reason = "one argument per scan input")]
fn handle_chunk(
    scan: &mut Scan<'_>,
    partial: &mut Vec<u8>,
    partial_ascii: &mut bool,
    ascii_mode: &mut bool,
    chunk: &[u8],
) -> Result<Option<State>, ()> {
    if chunk.iter().all(|byte| is_ascii_ws(*byte))
        && partial.iter().all(|byte| is_ascii_ws(*byte))
    {
        // Keep the trailing whitespace as the next line's start, so a
        // whitespace run crossing the chunk boundary keeps its indent.
        match chunk.iter().rposition(|byte| *byte == b'\n') {
            Some(index) => {
                partial.clear();
                let rest = chunk.get(index.saturating_add(1)..).unwrap_or(&[]);
                partial.extend_from_slice(rest);
            }
            None => partial.extend_from_slice(chunk),
        }
        return Ok(None);
    }
    let chunk_ascii = *ascii_mode && chunk.is_ascii();
    if *ascii_mode && !chunk_ascii {
        *ascii_mode = false;
    }
    process_chunk(scan, partial, partial_ascii, chunk, chunk_ascii)
}

#[expect(clippy::too_many_arguments, reason = "one argument per scan input")]
fn process_chunk(
    scan: &mut Scan<'_>,
    partial: &mut Vec<u8>,
    partial_ascii: &mut bool,
    chunk: &[u8],
    chunk_ascii: bool,
) -> Result<Option<State>, ()> {
    let mut pos = 0_usize;
    while pos < chunk.len() {
        let rest = chunk.get(pos..).unwrap_or(&[]);
        let Some(found) = memchr(b'\n', rest) else {
            break;
        };
        let end = pos.saturating_add(found);
        let Some(line) = chunk.get(pos..end) else {
            return Err(());
        };
        match feed_line(scan, partial, partial_ascii, line, chunk_ascii) {
            Ok(Some(state)) => return Ok(Some(state)),
            Ok(None) => {}
            Err(()) => return Err(()),
        }
        pos = end.saturating_add(1);
    }
    let rest = chunk.get(pos..).unwrap_or(&[]);
    partial.extend_from_slice(rest);
    if !chunk_ascii {
        *partial_ascii = false;
    }
    Ok(None)
}

#[expect(clippy::too_many_arguments, reason = "one argument per scan input")]
fn feed_line(
    scan: &mut Scan<'_>,
    partial: &mut Vec<u8>,
    partial_ascii: &mut bool,
    line: &[u8],
    chunk_ascii: bool,
) -> Result<Option<State>, ()> {
    if partial.is_empty() {
        scan.line_bytes(line, chunk_ascii)
    } else {
        partial.extend_from_slice(line);
        let result = scan.line_bytes(partial, *partial_ascii && chunk_ascii);
        partial.clear();
        *partial_ascii = true;
        result
    }
}

/// Reports whether `text` holds content, optionally only under `section`.
#[cfg(test)]
#[must_use]
pub fn presence(text: &str, kind: Kind, section: Option<&str>) -> State {
    let mut scan = Scan::new(kind, section);
    for line in text.lines() {
        if let Some(state) = scan.line(line) {
            return state;
        }
    }
    scan.finish()
}

/// One pass over a note's lines, answering as soon as the state can no longer
/// change.
#[expect(
    clippy::struct_excessive_bools,
    reason = "a fence and a section's content are independent"
)]
struct Scan<'a> {
    kind: Kind,
    name: Option<&'a str>,
    level: Option<usize>,
    content: bool,
    fence: bool,
}

/// What the first byte of a line decides, if anything.
enum FirstByte {
    Fallthrough,
    Settled(Option<State>),
}

impl<'a> Scan<'a> {
    fn new(kind: Kind, section: Option<&'a str>) -> Self {
        Self {
            kind,
            name: section.map(str::trim).filter(|value| !value.is_empty()),
            level: None,
            content: false,
            fence: false,
        }
    }

    /// The state, when `line` settles it.
    fn line(&mut self, line: &str) -> Option<State> {
        if self.name.is_none() {
            return (!line.trim().is_empty()).then_some(State::Content);
        }
        if !self.kind.markup() {
            return Some(State::Problem(Problem::MissingHeading));
        }
        if is_fence(line) {
            self.fence = !self.fence;
            return None;
        }
        if !self.fence
            && let Some((depth, title)) = parse_heading(line, self.kind)
        {
            return self.heading(depth, title);
        }
        if self.level.is_some() && !line.trim().is_empty() {
            self.content = true;
            return Some(State::Content);
        }
        None
    }

    /// `line` without its terminator. A non-ASCII line goes through the
    /// `str` path, so invalid UTF-8 is reported exactly as `lines` did.
    fn line_bytes(
        &mut self,
        raw: &[u8],
        ascii: bool,
    ) -> Result<Option<State>, ()> {
        let line = match raw.last() {
            Some(b'\r') => {
                raw.get(..raw.len().saturating_sub(1)).unwrap_or(&[])
            }
            _ => raw,
        };
        if ascii || line.is_ascii() {
            Ok(self.line_ascii(line))
        } else {
            from_utf8(line)
                .ok()
                .map_or(Err(()), |text| Ok(self.line(text)))
        }
    }

    fn line_ascii(&mut self, line: &[u8]) -> Option<State> {
        if self.name.is_none() {
            return match line.first() {
                Some(byte) if !is_ascii_ws(*byte) => Some(State::Content),
                _ => (!is_blank_ascii(line)).then_some(State::Content),
            };
        }
        if !self.kind.markup() {
            return Some(State::Problem(Problem::MissingHeading));
        }
        if matches!(line.first(), Some(byte) if is_ascii_ws(*byte))
            && is_blank_ascii(line)
        {
            return None;
        }
        // Fast dispatch on the first byte. Anything that could be a heading,
        // a fence, or indented content falls through to the full checks.
        if let FirstByte::Settled(state) = self.first_byte_decides(line) {
            return state;
        }
        if is_fence_ascii(line) {
            self.fence = !self.fence;
            return None;
        }
        if !self.fence
            && let Some((depth, title)) = parse_heading_ascii(line, self.kind)
        {
            let text = from_utf8(title).ok()?;
            return self.heading(depth, text);
        }
        if self.level.is_some() && !is_blank_ascii(line) {
            self.content = true;
            return Some(State::Content);
        }
        None
    }

    /// The settled state when the first byte alone decides this line.
    /// `Fallthrough` means the full fence and heading checks need to run.
    fn first_byte_decides(&mut self, line: &[u8]) -> FirstByte {
        let Some(first) = line.first().copied() else {
            return FirstByte::Fallthrough;
        };
        if self.level.is_some()
            && !is_ascii_ws(first)
            && !matches!(first, b'#' | b'=' | b'`' | b'~')
        {
            self.content = true;
            return FirstByte::Settled(Some(State::Content));
        }
        if self.level.is_some() {
            return FirstByte::Fallthrough;
        }
        match first {
            b'#' if self.kind == Kind::Markdown => FirstByte::Fallthrough,
            b'=' if self.kind == Kind::Typst => FirstByte::Fallthrough,
            b'`' | b'~' | b' ' | b'\t' | 0x0B | 0x0C => FirstByte::Fallthrough,
            _ => FirstByte::Settled(None),
        }
    }

    fn heading(&mut self, depth: usize, title: &str) -> Option<State> {
        if self.level.is_some_and(|level| depth <= level) {
            return Some(self.settled());
        }
        let found = self.name.is_some_and(|name| same_heading(title, name));
        if self.level.is_none() && found {
            self.level = Some(depth);
        }
        None
    }

    const fn finish(&self) -> State {
        match self.level {
            Some(_) => self.settled(),
            None if self.name.is_none() => State::Empty,
            None => State::Problem(Problem::MissingHeading),
        }
    }

    const fn settled(&self) -> State {
        if self.content {
            State::Content
        } else {
            State::Empty
        }
    }
}

fn same_heading(found: &str, wanted: &str) -> bool {
    let heading = found.trim();
    let target = wanted.trim();
    if heading.is_ascii() && target.is_ascii() {
        return heading.eq_ignore_ascii_case(target);
    }
    heading.to_lowercase() == target.to_lowercase()
}

/// Turns a heading setting into the text to match. A Markdown or Typst marker
/// prefix is dropped when a space follows it, so `## Todo` and `= Later` work.
#[must_use]
pub fn normalized_section(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let marker = trimmed
        .bytes()
        .take_while(|byte| *byte == b'#' || *byte == b'=')
        .count();
    let text = match trimmed.get(marker..) {
        Some(after) if starts_with_space(after) => after.trim(),
        Some(_) | None => trimmed,
    };
    if text.is_empty() { None } else { Some(text) }
}

const fn is_ascii_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
}

fn is_blank_ascii(line: &[u8]) -> bool {
    line.iter().all(|byte| is_ascii_ws(*byte))
}

fn trim_ascii_start(line: &[u8]) -> &[u8] {
    let start = line
        .iter()
        .position(|byte| !is_ascii_ws(*byte))
        .unwrap_or(line.len());
    line.get(start..).unwrap_or(&[])
}

fn trim_ascii_end(line: &[u8]) -> &[u8] {
    let end = line
        .iter()
        .rposition(|byte| !is_ascii_ws(*byte))
        .map_or(0, |index| index.saturating_add(1));
    line.get(..end).unwrap_or(&[])
}

fn trim_ascii(line: &[u8]) -> &[u8] {
    trim_ascii_end(trim_ascii_start(line))
}

fn is_fence(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

fn is_fence_ascii(line: &[u8]) -> bool {
    let trimmed = trim_ascii_start(line);
    trimmed.starts_with(b"```") || trimmed.starts_with(b"~~~")
}

fn parse_heading(line: &str, kind: Kind) -> Option<(usize, &str)> {
    match kind {
        Kind::Markdown => markdown_heading(line),
        Kind::Typst => typst_heading(line),
        Kind::Plain => None,
    }
}

fn parse_heading_ascii(line: &[u8], kind: Kind) -> Option<(usize, &[u8])> {
    match kind {
        Kind::Markdown => markdown_heading_ascii(line),
        Kind::Typst => typst_heading_ascii(line),
        Kind::Plain => None,
    }
}

fn markdown_heading_ascii(line: &[u8]) -> Option<(usize, &[u8])> {
    let indent = line.iter().take_while(|byte| **byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let trimmed = line.get(indent..)?;
    let depth = trimmed.iter().take_while(|byte| **byte == b'#').count();
    if !(1..=6).contains(&depth) {
        return None;
    }
    let after = trimmed.get(depth..)?;
    if !matches!(after.first(), Some(b' ' | b'\t')) {
        return None;
    }
    let text = strip_closing_hashes_ascii(trim_ascii(after));
    if text.is_empty() {
        return None;
    }
    Some((depth, text))
}

fn typst_heading_ascii(line: &[u8]) -> Option<(usize, &[u8])> {
    if matches!(line.first(), Some(b' ' | b'\t')) {
        return None;
    }
    let depth = line.iter().take_while(|byte| **byte == b'=').count();
    if !(1..=6).contains(&depth) {
        return None;
    }
    let after = line.get(depth..)?;
    if !matches!(after.first(), Some(b' ' | b'\t')) {
        return None;
    }
    let text = trim_ascii(after);
    if text.is_empty() {
        return None;
    }
    Some((depth, text))
}

fn strip_closing_hashes_ascii(text: &[u8]) -> &[u8] {
    let end = text
        .iter()
        .rposition(|byte| *byte != b'#')
        .map_or(0, |index| index.saturating_add(1));
    if end == text.len() {
        return text;
    }
    let before = text.get(..end).unwrap_or(&[]);
    if before.is_empty() || before.last().is_some_and(|byte| is_ascii_ws(*byte))
    {
        trim_ascii_end(before)
    } else {
        text
    }
}

fn markdown_heading(line: &str) -> Option<(usize, &str)> {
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
    Some((depth, text))
}

fn typst_heading(line: &str) -> Option<(usize, &str)> {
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
    Some((depth, text))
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
    use std::fs;

    use super::*;
    use crate::test_context;

    #[test]
    fn a_heading_setting_drops_its_marker() {
        assert_eq!(normalized_section("  ## Todo  "), Some("Todo"));
        assert_eq!(normalized_section("= Later"), Some("Later"));
        assert_eq!(normalized_section("#hashtag"), Some("#hashtag"));
        assert_eq!(normalized_section("   "), None);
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
    fn a_note_that_cannot_be_read_is_a_problem() {
        let directory = test_context::temp_dir();
        assert_eq!(read(&directory, None), State::Problem(Problem::Unreadable));
        let path = directory.join("note.txt");
        fs::write(&path, [0xff, 0xfe]).expect("note");
        assert_eq!(read(&path, None), State::Problem(Problem::Unreadable));
    }

    #[test]
    fn whitespace_crossing_a_chunk_boundary_keeps_its_indent() {
        let directory = test_context::temp_dir();
        let path = directory.join("note.typ");
        fs::write(&path, "ab\n\n  = Todo\nx\n").expect("note");
        let mut buffer = [0_u8; 3];
        assert_eq!(
            scan_with_buffer(&path, Some("Todo"), Kind::Typst, &mut buffer),
            State::Problem(Problem::MissingHeading)
        );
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

#[cfg(test)]
mod prop_tests {
    use std::fs;
    use std::path::PathBuf;

    use proptest::collection::vec;
    use proptest::prelude::{Just, ProptestConfig};
    use proptest::prop_assert_eq;
    use proptest::prop_oneof;
    use proptest::proptest;
    use proptest::strategy::Strategy;

    use super::*;
    use crate::test_context;

    fn line_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(String::new()),
            Just(" ".to_owned()),
            Just("\t".to_owned()),
            Just("x".to_owned()),
            Just("buy milk".to_owned()),
            Just("  indented".to_owned()),
            Just("# Title".to_owned()),
            Just("#Todo".to_owned()),
            Just("## Todo".to_owned()),
            Just("## todo".to_owned()),
            Just("## Todo ##".to_owned()),
            Just("## Later".to_owned()),
            Just("### Nested".to_owned()),
            Just("   ## Sub".to_owned()),
            Just("    ## Code".to_owned()),
            Just("####### Seven".to_owned()),
            Just("= Todo".to_owned()),
            Just("== Sub".to_owned()),
            Just("=Todo".to_owned()),
            Just("```".to_owned()),
            Just("~~~".to_owned()),
            Just("café".to_owned()),
        ]
    }

    fn lines_strategy() -> impl Strategy<Value = Vec<String>> {
        vec(line_strategy(), 0..14)
    }

    fn kind_strategy() -> impl Strategy<Value = Kind> {
        prop_oneof![Just(Kind::Markdown), Just(Kind::Typst), Just(Kind::Plain),]
    }

    fn section_strategy() -> impl Strategy<Value = Option<String>> {
        prop_oneof![
            Just(None),
            Just(Some("Todo".to_owned())),
            Just(Some("todo".to_owned())),
            Just(Some(" Nested ".to_owned())),
            Just(Some("Later".to_owned())),
            Just(Some("Missing".to_owned())),
            Just(Some(String::new())),
        ]
    }

    fn text_of(lines: &[String]) -> String {
        let mut text = String::new();
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        text
    }

    // The whole-file meaning of a note, written without early exit. The second
    // value is the index of the line that settles the state, when one does.
    fn oracle(
        lines: &[String],
        kind: Kind,
        section: Option<&str>,
    ) -> (State, Option<usize>) {
        let wanted = section.map(str::trim).filter(|value| !value.is_empty());
        wanted.map_or_else(
            || whole_file_oracle(lines),
            |name| section_oracle(lines, kind, name),
        )
    }

    fn whole_file_oracle(lines: &[String]) -> (State, Option<usize>) {
        lines
            .iter()
            .position(|line| !line.trim().is_empty())
            .map_or((State::Empty, None), |index| (State::Content, Some(index)))
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "the section scan mirrors the production loop"
    )]
    fn section_oracle(
        lines: &[String],
        kind: Kind,
        name: &str,
    ) -> (State, Option<usize>) {
        if !kind.markup() {
            let settled = (!lines.is_empty()).then_some(0);
            return (State::Problem(Problem::MissingHeading), settled);
        }
        let mut fence = false;
        let mut target: Option<usize> = None;
        for (index, line) in lines.iter().enumerate() {
            if is_fence(line) {
                fence = !fence;
                continue;
            }
            let heading = if fence {
                None
            } else {
                parse_heading(line, kind)
            };
            if let Some((depth, title)) = heading {
                match target {
                    Some(level) if depth <= level => {
                        return (State::Empty, Some(index));
                    }
                    None if same_heading(title, name) => target = Some(depth),
                    _ => {}
                }
                continue;
            }
            if target.is_some() && !line.trim().is_empty() {
                return (State::Content, Some(index));
            }
        }
        match target {
            Some(_) => (State::Empty, None),
            None => (State::Problem(Problem::MissingHeading), None),
        }
    }

    struct RemoveOnDrop(PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_note(
        lines: &[String],
        kind: Kind,
        tail: &[u8],
    ) -> (RemoveOnDrop, PathBuf) {
        let directory = test_context::temp_dir();
        let cleanup = RemoveOnDrop(directory.clone());
        let extension = match kind {
            Kind::Markdown => "md",
            Kind::Typst => "typ",
            Kind::Plain => "txt",
        };
        let path = directory.join(format!("note.{extension}"));
        let mut bytes = text_of(lines).into_bytes();
        bytes.extend_from_slice(tail);
        fs::write(&path, bytes).expect("note");
        (cleanup, path)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn presence_matches_the_whole_file_oracle(
            case in (lines_strategy(), kind_strategy(), section_strategy())
        ) {
            let (lines, kind, section) = case;
            let wanted = oracle(&lines, kind, section.as_deref()).0;
            prop_assert_eq!(presence(&text_of(&lines), kind, section.as_deref()), wanted);
        }

        #[test]
        fn read_matches_the_oracle_for_valid_files(
            case in (lines_strategy(), kind_strategy(), section_strategy())
        ) {
            let (lines, kind, section) = case;
            let (_cleanup, path) = write_note(&lines, kind, b"");
            let wanted = oracle(&lines, kind, section.as_deref()).0;
            prop_assert_eq!(read(&path, section.as_deref()), wanted);
        }

        #[test]
        fn read_stops_before_invalid_utf8_once_settled(
            case in (lines_strategy(), kind_strategy(), section_strategy())
        ) {
            let (lines, kind, section) = case;
            let (wanted, settled) = oracle(&lines, kind, section.as_deref());
            let kept_count = settled.map_or(lines.len(), |index| index.saturating_add(1));
            let kept = lines.get(..kept_count).expect("kept lines");
            let (_cleanup, path) = write_note(kept, kind, b"\xff\xfe not utf8\n");
            let expected = if settled.is_some() {
                wanted
            } else {
                State::Problem(Problem::Unreadable)
            };
            prop_assert_eq!(read(&path, section.as_deref()), expected);
        }

    }
}
