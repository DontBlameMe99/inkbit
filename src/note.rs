//! The watched note: which headings it has, and whether it holds content.
//!
//! Two dialects have pickable headings: Markdown (`#`, `##`, and setext
//! `===` and `---` underlines) and Typst (`=`, `==`). Everything else is
//! watched as a whole file, with no heading mode.
//! A heading ends the section it belongs to when one of the same or a higher
//! level follows, so nested subheadings stay part of their parent.

use std::cell::RefCell;
use std::env::var_os;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read};
use std::mem::take;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::from_utf8;
use std::sync::Mutex;

use memchr::memchr2;

use crate::lock;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Markdown,
    Typst,
    Plain,
}

impl Kind {
    /// The dialect for `path`. Only `.md`, `.markdown`, and `.typ` are markup.
    pub fn of(path: &Path) -> Self {
        match path.extension().and_then(|value| value.to_str()) {
            Some(value)
                if value.eq_ignore_ascii_case("md")
                    || value.eq_ignore_ascii_case("markdown") =>
            {
                Self::Markdown
            }
            Some(value) if value.eq_ignore_ascii_case("typ") => Self::Typst,
            _ => Self::Plain,
        }
    }

    /// Whether a section can be picked in this dialect.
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
#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Target {
    None,
    Path(PathBuf),
    NotAbsolute(String),
}

/// The configured path, borrowed where the setting allows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TargetRef<'a> {
    None,
    Path(&'a Path),
    Owned(PathBuf),
    NotAbsolute(&'a str),
}

impl TargetRef<'_> {
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::None | Self::NotAbsolute(_) => None,
            Self::Path(path) => Some(path),
            Self::Owned(path) => Some(path.as_path()),
        }
    }
}

#[cfg(test)]
/// Resolves the configured path. `~/` is expanded, anything else must be
/// absolute, because the helper's working directory is not the user's home.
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
pub fn resolve_ref(raw: &str) -> TargetRef<'_> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return TargetRef::None;
    }
    if trimmed == "~" || trimmed.starts_with("~/") {
        let rest = trimmed.strip_prefix("~/").unwrap_or("");
        return usable_home(var_os("HOME")).map_or(
            TargetRef::NotAbsolute(trimmed),
            |home| {
                TargetRef::Owned(if trimmed == "~" {
                    PathBuf::from(home)
                } else {
                    Path::new(&home).join(rest)
                })
            },
        );
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        TargetRef::Path(path)
    } else {
        TargetRef::NotAbsolute(trimmed)
    }
}

/// A `HOME` that is unset, empty, or relative cannot anchor an absolute
/// path, so `~` stays unresolved instead of producing a relative one.
fn usable_home(home: Option<OsString>) -> Option<OsString> {
    home.filter(|value| Path::new(value).is_absolute())
}

/// The `(dev, ino)` identity of the file at `path`, if it can be stat-ed.
pub fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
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

fn cache_lookup(
    path: &Path,
    section: Option<&str>,
    kind: Kind,
    fingerprint: &Fingerprint,
) -> Option<State> {
    let cache = lock(&CACHE);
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
fn cache_store(
    path: &Path,
    section: Option<&str>,
    kind: Kind,
    fingerprint: Fingerprint,
    state: State,
) {
    let mut cache = lock(&CACHE);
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
pub fn read(path: &Path, section: Option<&str>) -> State {
    read_with_kind(path, Kind::of(path), section)
}

/// Reads `path`, treating it as `kind` instead of sniffing the extension.
/// The watcher canonicalizes symlinks, so it passes the kind of the
/// configured path to parse what the user picked.
#[must_use]
pub fn read_with_kind(path: &Path, kind: Kind, section: Option<&str>) -> State {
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
    // A CR at the end of a chunk waits for the next byte, which shows
    // whether it ended a CRLF or a lone CR line.
    let mut held_cr = false;
    loop {
        let count = match file.read(buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => return State::Problem(Problem::Unreadable),
        };
        let Some(chunk) = buffer.get(..count) else {
            return State::Problem(Problem::Unreadable);
        };
        let mut pos = 0_usize;
        if held_cr {
            if let Some(state) = scan.line_bytes(&partial) {
                return state;
            }
            partial.clear();
            held_cr = false;
            if chunk.first() == Some(&b'\n') {
                pos = 1;
            }
        }
        while pos < chunk.len() {
            let rest = chunk.get(pos..).unwrap_or(&[]);
            let Some(found) = memchr2(b'\r', b'\n', rest) else {
                partial.extend_from_slice(rest);
                break;
            };
            let end = pos.saturating_add(found);
            if chunk.get(end) == Some(&b'\r')
                && end == chunk.len().saturating_sub(1)
            {
                partial.extend_from_slice(chunk.get(pos..end).unwrap_or(&[]));
                held_cr = true;
                break;
            }
            partial.extend_from_slice(chunk.get(pos..end).unwrap_or(&[]));
            if let Some(state) = scan.line_bytes(&partial) {
                return state;
            }
            partial.clear();
            pos = end.saturating_add(1);
            if chunk.get(end) == Some(&b'\r') && chunk.get(pos) == Some(&b'\n')
            {
                pos = pos.saturating_add(1);
            }
        }
    }
    if (held_cr || !partial.is_empty())
        && let Some(state) = scan.line_bytes(&partial)
    {
        return state;
    }
    scan.finish()
}

/// Reports whether `text` holds content, optionally only under `section`.
#[cfg(test)]
pub fn presence(text: &str, kind: Kind, section: Option<&str>) -> State {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut scan = Scan::new(kind, section);
    for line in normalized.lines() {
        if let Some(state) = scan.line_bytes(line.as_bytes()) {
            return state;
        }
    }
    scan.finish()
}

/// One pass over a note's lines, answering as soon as the state can no longer
/// change.
struct Fence {
    marker: u8,
    len: usize,
}

type FenceRun<'a> = (u8, usize, &'a str);

struct Scan<'a> {
    kind: Kind,
    name: Option<&'a str>,
    level: Option<usize>,
    fence: Option<Fence>,
    first: bool,
    // Trimmed previous line that a setext underline would make a heading.
    // Empty when there is no candidate. Reused across lines.
    pending: String,
}

impl<'a> Scan<'a> {
    fn new(kind: Kind, section: Option<&'a str>) -> Self {
        Self {
            kind,
            name: section.map(str::trim).filter(|value| !value.is_empty()),
            level: None,
            fence: None,
            first: true,
            pending: String::new(),
        }
    }

    /// The state, when `line` settles it.
    fn line(&mut self, mut line: &str) -> Option<State> {
        if self.first {
            self.first = false;
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        if self.name.is_none() {
            return (!line.trim().is_empty()).then_some(State::Content);
        }
        if !self.kind.markup() {
            return Some(State::Problem(Problem::MissingHeading));
        }
        if self.fence_line(line) {
            return None;
        }
        if self.fence.is_none()
            && let Some((depth, title)) = parse_heading(line, self.kind)
        {
            return self.heading(depth, title);
        }
        if self.kind == Kind::Markdown
            && self.fence.is_none()
            && is_setext_candidate(line)
        {
            self.pending.push_str(line.trim());
            return None;
        }
        if self.level.is_some() && !line.trim().is_empty() {
            return Some(State::Content);
        }
        None
    }

    /// `line` without its terminator. Invalid UTF-8 settles as unreadable,
    /// so a state settled before bad bytes still wins.
    fn line_bytes(&mut self, raw: &[u8]) -> Option<State> {
        let line = match raw.last() {
            Some(b'\r') => {
                raw.get(..raw.len().saturating_sub(1)).unwrap_or(&[])
            }
            _ => raw,
        };
        if !self.pending.is_empty() {
            if self.kind == Kind::Markdown
                && self.fence.is_none()
                && let Some(depth) = setext_depth_ascii(line)
            {
                let title = take(&mut self.pending);
                return self.heading(depth, &title);
            }
            self.pending.clear();
            if self.level.is_some() {
                return Some(State::Content);
            }
        }
        from_utf8(line)
            .map_or(Some(State::Problem(Problem::Unreadable)), |text| {
                self.line(text)
            })
    }

    /// Updates fence state for a `str` line. Returns whether the line is a
    /// fence delimiter, including one that opens or closes a fence.
    fn fence_line(&mut self, line: &str) -> bool {
        let Some(run) = fence_run(line) else {
            return false;
        };
        match self.fence.take() {
            Some(open) => self.close_fence(open, run),
            None => self.open_fence(run),
        }
    }

    fn close_fence(&mut self, open: Fence, run: FenceRun<'_>) -> bool {
        let (marker, len, rest) = run;
        let closes =
            open.marker == marker && len >= open.len && rest.trim().is_empty();
        self.fence = (!closes).then_some(open);
        closes
    }

    fn open_fence(&mut self, run: FenceRun<'_>) -> bool {
        let (marker, len, rest) = run;
        if marker == b'`' && rest.contains('`') {
            return false;
        }
        self.fence = Some(Fence { marker, len });
        true
    }

    fn heading(&mut self, depth: usize, title: &str) -> Option<State> {
        if self.level.is_some_and(|level| depth <= level) {
            return Some(State::Empty);
        }
        let found = self.name.is_some_and(|name| same_heading(title, name));
        if self.level.is_none() && found {
            self.level = Some(depth);
        }
        None
    }

    const fn finish(&self) -> State {
        if self.level.is_none() && self.name.is_some() {
            State::Problem(Problem::MissingHeading)
        } else if self.level.is_some() && !self.pending.is_empty() {
            State::Content
        } else {
            State::Empty
        }
    }
}

fn same_heading(found: &str, wanted: &str) -> bool {
    fold(found) == fold(wanted)
}

/// Case folding for matching, with whitespace runs collapsed. Lowercasing
/// alone misses pairs like `STRASSE` and `Straße`, or a Greek final sigma.
fn fold(text: &str) -> String {
    let mut folded = String::new();
    for word in text.split_whitespace() {
        if !folded.is_empty() {
            folded.push(' ');
        }
        for ch in word.chars() {
            match ch {
                'ß' | 'ẞ' => folded.push_str("ss"),
                'ς' => folded.push('σ'),
                _ => folded.extend(ch.to_lowercase()),
            }
        }
    }
    folded
}

/// Turns a heading setting into the text to match. A Markdown or Typst marker
/// prefix is dropped when a space follows it, so `## Todo` and `= Later` work.
pub fn normalized_section(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|value| value == '#' || value == '=') {
        return None;
    }
    let after = trimmed.trim_start_matches(['#', '=']);
    let dropped = after.len() < trimmed.len() && after.starts_with([' ', '\t']);
    let text = if dropped { after.trim() } else { trimmed };
    let stripped = if dropped && trimmed.starts_with('#') {
        strip_closing_hashes(text)
    } else {
        text
    };
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
}

const fn is_ascii_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
}

fn fence_run(line: &str) -> Option<FenceRun<'_>> {
    let trimmed = line.trim_start();
    let marker = *trimmed.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|byte| *byte == marker).count();
    if len < 3 {
        return None;
    }
    Some((marker, len, trimmed.get(len..)?))
}

fn setext_depth_ascii(line: &[u8]) -> Option<usize> {
    let indent = line.iter().take_while(|byte| **byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = line.get(indent..)?;
    let marker = *rest.first()?;
    if marker != b'=' && marker != b'-' {
        return None;
    }
    let run = rest.iter().take_while(|byte| **byte == marker).count();
    let after = rest.get(run..)?;
    if !after.iter().all(|byte| is_ascii_ws(*byte)) {
        return None;
    }
    Some(if marker == b'=' { 1 } else { 2 })
}

/// Whether `line` could be the title line of a setext heading. Blank lines,
/// indented code, and underline lines on their own are not titles.
fn is_setext_candidate(line: &str) -> bool {
    !line.trim().is_empty() && is_setext_candidate_ascii(line.as_bytes())
}

fn is_setext_candidate_ascii(line: &[u8]) -> bool {
    let indent = line.iter().take_while(|byte| **byte == b' ').count();
    if indent > 3 {
        return false;
    }
    if matches!(line.get(indent), Some(b'\t')) {
        return false;
    }
    if is_block_start(line.get(indent..).unwrap_or(&[])) {
        return false;
    }
    setext_depth_ascii(line).is_none()
}

/// Whether `rest` starts a list item or a blockquote. Such a line is a
/// block of its own, so a following underline cannot make it a heading.
fn is_block_start(rest: &[u8]) -> bool {
    match rest.first() {
        Some(b'>') => true,
        Some(b'-' | b'*' | b'+') => {
            matches!(rest.get(1), None | Some(b' ' | b'\t'))
        }
        Some(byte) if byte.is_ascii_digit() => {
            let digits =
                rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let after = rest.get(digits..).unwrap_or(&[]);
            digits <= 9
                && matches!(after.first(), Some(b'.' | b')'))
                && matches!(after.get(1), None | Some(b' ' | b'\t'))
        }
        _ => false,
    }
}

fn parse_heading(line: &str, kind: Kind) -> Option<(usize, &str)> {
    let (trimmed, marker) = match kind {
        Kind::Markdown => {
            let trimmed = line.trim_start_matches(' ');
            if line.len().saturating_sub(trimmed.len()) > 3 {
                return None;
            }
            (trimmed, b'#')
        }
        Kind::Typst => {
            if line.starts_with([' ', '\t']) {
                return None;
            }
            (line, b'=')
        }
        Kind::Plain => return None,
    };
    let depth = trimmed.bytes().take_while(|byte| *byte == marker).count();
    if depth == 0 || (matches!(kind, Kind::Markdown) && depth > 6) {
        return None;
    }
    let after = trimmed.get(depth..)?;
    if after.is_empty() {
        return Some((depth, ""));
    }
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let text = if matches!(kind, Kind::Markdown) {
        strip_closing_hashes(after.trim())
    } else {
        after.trim()
    };
    Some((depth, text))
}

fn strip_closing_hashes(text: &str) -> &str {
    let trimmed = text.trim_end_matches('#');
    if trimmed.len() == text.len()
        || !(trimmed.is_empty() || trimmed.ends_with(char::is_whitespace))
    {
        return text;
    }
    trimmed.trim_end()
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
        assert_eq!(normalized_section("## Todo ##"), Some("Todo"));
        assert_eq!(normalized_section("   "), None);
        assert_eq!(normalized_section("##"), None);
        assert_eq!(normalized_section("="), None);
    }

    #[test]
    fn an_empty_section_is_empty() {
        let text = "## Todo\n\n## Later\nx\n";
        assert_eq!(presence(text, Kind::Markdown, Some("Todo")), State::Empty);
        let text = "## Todo\n### Nested\n";
        assert_eq!(presence(text, Kind::Markdown, Some("Todo")), State::Empty);
        assert_eq!(
            presence("# Title\n", Kind::Plain, Some("Title")),
            State::Problem(Problem::MissingHeading)
        );
        let text = "## Todo\n\ntext\n\n### Nested\n\nmore\n\n## Later\nx\n";
        assert_eq!(
            presence(text, Kind::Markdown, Some("Nested")),
            State::Content
        );
        assert_eq!(
            presence("## Other\nx\n", Kind::Markdown, Some("Todo")),
            State::Problem(Problem::MissingHeading)
        );
    }

    #[test]
    fn a_note_that_cannot_be_read_is_a_problem() {
        let directory = test_context::temp_dir();
        assert_eq!(read(&directory, None), State::Problem(Problem::Unreadable));
        let path = directory.join("note.txt");
        fs::write(&path, [0xff, 0xfe]).expect("note");
        assert_eq!(read(&path, None), State::Problem(Problem::Unreadable));
        // Content settled before invalid bytes stays content.
        let path = directory.join("settled.txt");
        fs::write(&path, b"x\n\xff\n").expect("note");
        assert_eq!(read(&path, None), State::Content);
        let path = directory.join("settled.md");
        fs::write(&path, b"## Todo\nx\n\xff").expect("note");
        assert_eq!(read(&path, Some("Todo")), State::Content);
        let path = directory.join("settled-empty.md");
        fs::write(&path, b"## Todo\n#\n\xff").expect("note");
        assert_eq!(read(&path, Some("Todo")), State::Empty);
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
    fn resolve_rejects_relative_paths_and_bad_homes() {
        assert_eq!(
            resolve("notes.md"),
            Target::NotAbsolute("notes.md".to_owned())
        );
        assert!(matches!(resolve("/tmp/note.md"), Target::Path(_)));
        assert_eq!(usable_home(Some(OsString::from(""))), None);
        assert_eq!(usable_home(Some(OsString::from("relative"))), None);
        assert_eq!(usable_home(None), None);
        assert_eq!(
            usable_home(Some(OsString::from("/home/test"))),
            Some(OsString::from("/home/test"))
        );
    }

    #[test]
    fn a_bom_does_not_hide_the_first_heading() {
        assert_eq!(
            presence("\u{feff}## Todo\nx\n", Kind::Markdown, Some("Todo")),
            State::Content
        );
        assert_eq!(presence("\u{feff}\n", Kind::Plain, None), State::Empty);
        let directory = test_context::temp_dir();
        let path = directory.join("note.md");
        fs::write(&path, b"\xef\xbb\xbf## Todo\nx\n").expect("note");
        assert_eq!(read(&path, Some("Todo")), State::Content);
    }

    #[test]
    fn an_empty_heading_ends_a_section() {
        assert_eq!(
            presence("## Todo\n#\n", Kind::Markdown, Some("Todo")),
            State::Empty
        );
        assert_eq!(
            presence("## Todo\n# ##\nx\n", Kind::Markdown, Some("Todo")),
            State::Empty
        );
    }

    #[test]
    fn fences_close_only_on_the_same_marker() {
        assert_eq!(
            presence(
                "````\n```\n## Todo\n````\nx\n",
                Kind::Markdown,
                Some("Todo")
            ),
            State::Problem(Problem::MissingHeading)
        );
        assert_eq!(
            presence("```\n~~~\n## Todo\nx\n", Kind::Markdown, Some("Todo")),
            State::Problem(Problem::MissingHeading)
        );
        assert_eq!(
            presence(
                "```\n```rust\n## Todo\nx\n",
                Kind::Markdown,
                Some("Todo")
            ),
            State::Problem(Problem::MissingHeading)
        );
        assert_eq!(
            presence("```x```\n## Todo\nx\n", Kind::Markdown, Some("Todo")),
            State::Content
        );
    }

    #[test]
    fn matching_folds_case_and_space() {
        assert_eq!(
            presence("## Todo  List\nx\n", Kind::Markdown, Some("Todo List")),
            State::Content
        );
        assert_eq!(
            presence("## Straße\nx\n", Kind::Markdown, Some("STRASSE")),
            State::Content
        );
    }

    #[test]
    fn read_from_disk_follows_the_same_rules() {
        let directory = test_context::temp_dir();
        let cases = [
            (
                "fenced.md",
                "```\n## Todo\nx\n",
                Some("Todo"),
                State::Problem(Problem::MissingHeading),
            ),
            ("closed.md", "## Todo ##\nx\n", Some("Todo"), State::Content),
            (
                "empty-heading.md",
                "## Todo\n#\n",
                Some("Todo"),
                State::Empty,
            ),
            (
                "nested.md",
                "## Todo\n### Nested\nx\n",
                Some("Nested"),
                State::Content,
            ),
            (
                "deep.typ",
                "======= Todo\nx\n",
                Some("Todo"),
                State::Content,
            ),
        ];
        for (name, text, section, expected) in cases {
            let path = directory.join(name);
            fs::write(&path, text).expect("note");
            assert_eq!(read(&path, section), expected, "{name}");
        }
    }

    #[test]
    fn setext_and_line_endings_corpus() {
        use Kind::{Markdown as M, Plain as P, Typst as T};
        use State::{Content, Empty};
        let missing = State::Problem(Problem::MissingHeading);
        let check =
            |text: &str, kind: Kind, section: Option<&str>, expected: State| {
                assert_eq!(presence(text, kind, section), expected, "{text:?}");
            };
        check("Todo\n===\nx\n", M, Some("Todo"), Content);
        check("Todo\n---\nx\n", M, Some("Todo"), Content);
        check("Todo\n=\nx\n", M, Some("Todo"), Content);
        check("Todo\n-\nx\n", M, Some("Todo"), Content);
        check("Todo\n===\n", M, Some("Todo"), Empty);
        check("  Todo\n  ===   \nx\n", M, Some("Todo"), Content);
        check("Text before\n\nTodo\n---\nx\n", M, Some("Todo"), Content);
        check("## Todo\nLater\n---\nx\n", M, Some("Todo"), Empty);
        check("## Todo\nLater\n---\nx\n", M, Some("Later"), Content);
        check("Todo\n===\nLater\n---\nx\n", M, Some("Todo"), Content);
        check("Todo\n===\nLater\n===\nx\n", M, Some("Todo"), Empty);
        check("Todo\n---\n### Nested\nx\n", M, Some("Todo"), Content);
        check("## Todo\n- item\n---\n", M, Some("Todo"), Content);
        check("## Todo\n1. item\n---\n", M, Some("Todo"), Content);
        check("## Todo\n> quoted\n---\n", M, Some("Todo"), Content);
        check("Todo\n\n===\nx\n", M, Some("Todo"), missing);
        check("    Todo\n===\nx\n", M, Some("Todo"), missing);
        check("Todo\n    ===\nx\n", M, Some("Todo"), missing);
        check("===\nx\n", M, Some("Todo"), missing);
        check("\n---\nx\n", M, Some("Todo"), missing);
        check("Todo\n===\nx\n", T, Some("Todo"), missing);
        check("Todo\n===\nx\n", P, Some("Todo"), missing);
        check("== Todo\n= Later\nx\n", T, Some("Todo"), Empty);
        check("= Todo\rx\r", T, Some("Todo"), Content);
        check(
            "```\nTodo\n===\nx\n```\nTodo\n---\ny\n",
            M,
            Some("Todo"),
            Content,
        );
        check("```\nTodo\n===\nx\n", M, Some("Todo"), missing);
        check("~~~\nTodo\n---\nx\n~~~\n", M, Some("Todo"), missing);
        check("Todo\n```\n===\n```\n===\n", M, Some("Todo"), missing);
        check(
            "Todo\n===\n```\nLater\n---\n```\n",
            M,
            Some("Todo"),
            Content,
        );
        check("## Todo\n```\ncode\n```\n", M, Some("Todo"), Content);
        check("Todo\n---\nTodo\n---\nx\n", M, Some("Todo"), Empty);
        check("Todo\n===\n\nTodo\n===\nx\n", M, Some("Todo"), Empty);
        check("## Todo\n\n## Todo\nx\n", M, Some("Todo"), Empty);
        check("Todo\n---\n## Other\nx\n", M, Some("Todo"), Empty);
        check("Todo\n===\n\n#\n", M, Some("Todo"), Empty);
        check("Todo\n---\n##\n", M, Some("Todo"), Empty);
        check("\n===\nTodo\n---\nx\n", M, Some("Todo"), Content);
        check("Todo\r\n===\r\nx\r\n", M, Some("Todo"), Content);
        check("Todo\r\n---\r\n", M, Some("Todo"), Empty);
        check("## Todo\r\nLater\r\n---\r\nx\r\n", M, Some("Todo"), Empty);
        check("Todo\r===\rx\r", M, Some("Todo"), Content);
        check("Todo\r---\r", M, Some("Todo"), Empty);
        check("## Todo\rLater\r---\rx\r", M, Some("Todo"), Empty);
        check("Todo\r===\rLater\r---\rx\r", M, Some("Todo"), Content);
        check("Todo\r---\r\rx\r", M, Some("Todo"), Content);
        check("\r\rx\r", P, None, Content);
        check("## Todo\rx", M, Some("Todo"), Content);
    }

    #[test]
    fn crlf_and_cr_files_read_the_same_at_any_chunk_size() {
        let directory = test_context::temp_dir();
        let cases = [
            ("setext.md", "Todo\n===\nx\n", Some("Todo"), State::Content),
            (
                "setext-crlf.md",
                "Todo\r\n---\r\nx\r\n",
                Some("Todo"),
                State::Content,
            ),
            ("cr-only.md", "Todo\r---\rx\r", Some("Todo"), State::Content),
            (
                "cr-empty.md",
                "## Todo\rLater\r---\rx\r",
                Some("Todo"),
                State::Empty,
            ),
            (
                "setext-crlf-empty.md",
                "## Todo\r\nLater\r\n---\r\nx\r\n",
                Some("Todo"),
                State::Empty,
            ),
            (
                "fenced-setext.md",
                "```\nTodo\n===\nx\n```\n",
                Some("Todo"),
                State::Problem(Problem::MissingHeading),
            ),
            ("setext-eof.md", "Todo\n===", Some("Todo"), State::Empty),
            ("plain-cr.txt", "\r\rx\r", None, State::Content),
            (
                "cr-blank-lines.md",
                "## Todo\r \r  ## Later\n",
                Some("Todo"),
                State::Empty,
            ),
        ];
        for (name, text, section, expected) in cases {
            let path = directory.join(name);
            fs::write(&path, text).expect("note");
            assert_eq!(read(&path, section), expected, "{name}");
            for size in 1..=8_usize {
                let mut buffer = vec![0_u8; size];
                assert_eq!(
                    scan_with_buffer(
                        &path,
                        section,
                        Kind::of(&path),
                        &mut buffer
                    ),
                    expected,
                    "{name} buffer {size}"
                );
            }
        }
        // Pending content settles before invalid bytes on the next line.
        let path = directory.join("pending-before-invalid.md");
        fs::write(&path, b"## Todo\nLater\n\xff\n").expect("note");
        assert_eq!(read(&path, Some("Todo")), State::Content);
        for size in 1..=8_usize {
            let mut buffer = vec![0_u8; size];
            assert_eq!(
                scan_with_buffer(
                    &path,
                    Some("Todo"),
                    Kind::Markdown,
                    &mut buffer
                ),
                State::Content,
                "buffer {size}"
            );
        }
    }
}
