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

/// Resolves the configured path without allocating for an absolute path.
/// The `HOME` lookup runs only for `~` paths.
pub fn resolve_ref(raw: &str) -> TargetRef<'_> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return TargetRef::None;
    }
    if trimmed == "~" || trimmed.starts_with("~/") {
        return usable_home(var_os("HOME"))
            .map_or(TargetRef::NotAbsolute(trimmed), |home| {
                TargetRef::Owned(under_home(&home, trimmed))
            });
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

fn under_home(home: &OsString, trimmed: &str) -> PathBuf {
    if trimmed == "~" {
        return PathBuf::from(home);
    }
    let rest = trimmed
        .strip_prefix("~/")
        .unwrap_or("")
        .trim_start_matches('/');
    Path::new(home).join(rest)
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

/// Reads `path`, treating it as `kind` instead of sniffing the extension.
/// The watcher canonicalizes symlinks, so it passes the kind of the
/// configured path to parse what the user picked. An unchanged file is
/// answered from a fingerprint taken with `metadata`, without opening or
/// scanning it. The scan itself reads large chunks and stops as soon as
/// the answer cannot change any more.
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

/// The previous line could be a setext title. Only whether it folds to the
/// wanted heading is kept, and only while the section is not found yet. A
/// setext heading at or above the found level ends the section whatever
/// its title, so the text itself never needs to be stored.
#[derive(Clone, Copy)]
enum Pending {
    None,
    Candidate(bool),
}

struct Scan<'a> {
    kind: Kind,
    name: Option<&'a str>,
    // `name` folded once, so matching a heading allocates nothing.
    wanted_folded: Option<String>,
    level: Option<usize>,
    fence: Option<Fence>,
    first: bool,
    pending: Pending,
}

impl<'a> Scan<'a> {
    fn new(kind: Kind, section: Option<&'a str>) -> Self {
        let name = section.map(str::trim).filter(|value| !value.is_empty());
        let wanted_folded = name.map(fold);
        Self {
            kind,
            name,
            wanted_folded,
            level: None,
            fence: None,
            first: true,
            pending: Pending::None,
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
        // A plain first character cannot open a fence, be a heading, or
        // start a block, so the line can only be a setext candidate.
        if self.kind == Kind::Markdown
            && self.fence.is_none()
            && let Some(ch) = line.chars().next()
            && !ch.is_whitespace()
            && !matches!(
                ch,
                '#' | '`' | '~' | '>' | '-' | '*' | '+' | '=' | '_'
            )
            && !ch.is_ascii_digit()
        {
            self.mark_pending(line);
            return None;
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
            self.mark_pending(line);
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
        if let Pending::Candidate(found) = self.pending {
            self.pending = Pending::None;
            if self.kind == Kind::Markdown
                && self.fence.is_none()
                && let Some(depth) = setext_depth_ascii(line)
            {
                return self.heading_found(depth, found);
            }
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
        let found = self.matches_wanted(title);
        self.heading_found(depth, found)
    }

    fn heading_found(&mut self, depth: usize, found: bool) -> Option<State> {
        if self.level.is_some_and(|level| depth <= level) {
            return Some(State::Empty);
        }
        if self.level.is_none() && found {
            self.level = Some(depth);
        }
        None
    }

    fn mark_pending(&mut self, title: &str) {
        self.pending = Pending::Candidate(
            self.level.is_none() && self.matches_wanted(title),
        );
    }

    /// Whether `title` folds to the wanted heading. The folded wanted text
    /// is precomputed, so this compares streams and stops at the first
    /// differing character instead of allocating both folded strings.
    fn matches_wanted(&self, title: &str) -> bool {
        let Some(wanted) = self.wanted_folded.as_deref() else {
            return false;
        };
        let mut want = wanted.chars();
        let mut started = false;
        let mut space_pending = false;
        for ch in title.chars() {
            if ch.is_whitespace() {
                if started {
                    space_pending = true;
                }
                continue;
            }
            if space_pending {
                if want.next() != Some(' ') {
                    return false;
                }
                space_pending = false;
            }
            let mut expansion = ['\0'; 4];
            let mut count = 0_usize;
            match ch {
                'ß' | 'ẞ' => {
                    expansion = ['s', 's', '\0', '\0'];
                    count = 2;
                }
                'ς' => {
                    expansion = ['σ', '\0', '\0', '\0'];
                    count = 1;
                }
                _ => {
                    for (slot, lowered) in
                        expansion.iter_mut().zip(ch.to_lowercase())
                    {
                        *slot = lowered;
                        count = count.saturating_add(1);
                    }
                }
            }
            for folded in expansion.iter().take(count) {
                if want.next() != Some(*folded) {
                    return false;
                }
            }
            started = true;
        }
        want.next().is_none()
    }

    const fn finish(&self) -> State {
        if self.level.is_none() && self.name.is_some() {
            State::Problem(Problem::MissingHeading)
        } else if self.level.is_some()
            && matches!(self.pending, Pending::Candidate(_))
        {
            State::Content
        } else {
            State::Empty
        }
    }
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
    let after = match trimmed.chars().next() {
        Some('#') => trimmed.trim_start_matches('#'),
        Some('=') => trimmed.trim_start_matches('='),
        _ => trimmed,
    };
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
    let trimmed = line.trim_start_matches(' ');
    if line.len().saturating_sub(trimmed.len()) > 3 {
        return None;
    }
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
    if is_thematic_break(line.get(indent..).unwrap_or(&[])) {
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

fn is_thematic_break(rest: &[u8]) -> bool {
    let Some(&marker) = rest.first() else {
        return false;
    };
    if !matches!(marker, b'*' | b'-' | b'_') {
        return false;
    }
    let mut count = 0_usize;
    for byte in rest {
        if *byte == marker {
            count = count.saturating_add(1);
        } else if !matches!(*byte, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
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
    fn heading_settings_and_paths_resolve() {
        assert_eq!(normalized_section("  ## Todo  "), Some("Todo"));
        assert_eq!(normalized_section("#= Todo"), Some("#= Todo"));
        assert_eq!(normalized_section("=# Todo"), Some("=# Todo"));
        assert_eq!(normalized_section("= Later"), Some("Later"));
        assert_eq!(normalized_section("#hashtag"), Some("#hashtag"));
        assert_eq!(normalized_section("## Todo ##"), Some("Todo"));
        assert_eq!(normalized_section("   "), None);
        assert_eq!(normalized_section("##"), None);
        assert_eq!(normalized_section("="), None);
        assert_eq!(resolve_ref("notes.md"), TargetRef::NotAbsolute("notes.md"));
        assert!(matches!(resolve_ref("/tmp/note.md"), TargetRef::Path(_)));
        assert_eq!(usable_home(Some(OsString::from(""))), None);
        assert_eq!(usable_home(Some(OsString::from("relative"))), None);
        assert_eq!(usable_home(None), None);
        assert_eq!(
            usable_home(Some(OsString::from("/home/test"))),
            Some(OsString::from("/home/test"))
        );
        assert_eq!(
            under_home(&OsString::from("/home/test"), "~//notes.md"),
            PathBuf::from("/home/test/notes.md")
        );
        assert_eq!(
            under_home(&OsString::from("/home/test"), "~/notes.md"),
            PathBuf::from("/home/test/notes.md")
        );
        assert_eq!(
            under_home(&OsString::from("/home/test"), "~"),
            PathBuf::from("/home/test")
        );
    }

    #[test]
    fn a_note_that_cannot_be_read_is_a_problem() {
        let directory = test_context::temp_dir();
        assert_eq!(
            read_with_kind(&directory, Kind::of(&directory), None),
            State::Problem(Problem::Unreadable)
        );
        let path = directory.join("note.txt");
        fs::write(&path, [0xff, 0xfe]).expect("note");
        assert_eq!(
            read_with_kind(&path, Kind::of(&path), None),
            State::Problem(Problem::Unreadable)
        );
        // Content settled before invalid bytes stays content.
        let path = directory.join("settled.txt");
        fs::write(&path, b"x\n\xff\n").expect("note");
        assert_eq!(
            read_with_kind(&path, Kind::of(&path), None),
            State::Content
        );
        let path = directory.join("settled.md");
        fs::write(&path, b"## Todo\nx\n\xff").expect("note");
        assert_eq!(
            read_with_kind(&path, Kind::of(&path), Some("Todo")),
            State::Content
        );
        let path = directory.join("settled-empty.md");
        fs::write(&path, b"## Todo\n#\n\xff").expect("note");
        assert_eq!(
            read_with_kind(&path, Kind::of(&path), Some("Todo")),
            State::Empty
        );
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one table row per corpus case")]
    fn heading_corpus() {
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
        check("Todo\n---\n", M, Some("Todo"), Empty);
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
        // Section emptiness, nesting, and missing headings.
        check("## Todo\n\n## Later\nx\n", M, Some("Todo"), Empty);
        check("## Todo\n### Nested\n", M, Some("Todo"), Empty);
        check("# Title\n", P, Some("Title"), missing);
        check(
            "## Todo\n\ntext\n\n### Nested\n\nmore\n\n## Later\nx\n",
            M,
            Some("Nested"),
            Content,
        );
        check("## Other\nx\n", M, Some("Todo"), missing);
        // An empty heading still ends the section above it.
        check("## Todo\n#\n", M, Some("Todo"), Empty);
        check("## Todo\n# ##\nx\n", M, Some("Todo"), Empty);
        // Fences close only on the same marker, at least as long as the opener.
        check("````\n```\n## Todo\n````\nx\n", M, Some("Todo"), missing);
        check("```\n~~~\n## Todo\nx\n", M, Some("Todo"), missing);
        check("```\n```rust\n## Todo\nx\n", M, Some("Todo"), missing);
        check("```x```\n## Todo\nx\n", M, Some("Todo"), Content);
        // Matching folds case and repeated whitespace.
        check("## Todo  List\nx\n", M, Some("Todo List"), Content);
        check("## Straße\nx\n", M, Some("STRASSE"), Content);
        // A BOM does not hide the first heading.
        check("\u{feff}## Todo\nx\n", M, Some("Todo"), Content);
        check("\u{feff}\n", P, None, Empty);
        // A BOM after blank lines is not a file BOM.
        check("\n\u{feff}## Todo\nx\n", M, Some("Todo"), missing);
        check("\n\u{feff}", P, None, Content);
        // Fences follow the three-space indent rule.
        check("    ```\n## Todo\nx\n", M, Some("Todo"), Content);
        check("\t```\n## Todo\nx\n", M, Some("Todo"), Content);
        check("   ```\n## Todo\nx\n", M, Some("Todo"), missing);
        check("```\ncode\n    ```\n## Todo\nx\n", M, Some("Todo"), missing);
        check("```\ncode\n   ```\n## Todo\nx\n", M, Some("Todo"), Content);
        // Thematic breaks are not setext titles.
        check("***\n===\nx\n", M, Some("***"), missing);
        check("## Todo\n***\n===\nx\n", M, Some("Todo"), Content);
        check("___\n---\nx\n", M, Some("___"), missing);
        check("_Todo\n===\nx\n", M, Some("_Todo"), Content);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table row per disk edge case"
    )]
    fn disk_reads_match_at_any_chunk_size() {
        let directory = test_context::temp_dir();
        let missing = State::Problem(Problem::MissingHeading);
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
                "cr-setext-empty.md",
                "Todo\r---\r",
                Some("Todo"),
                State::Empty,
            ),
            (
                "cr-blank-setext.md",
                "Todo\r---\r\rx\r",
                Some("Todo"),
                State::Content,
            ),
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
                missing,
            ),
            ("fenced.md", "```\n## Todo\nx\n", Some("Todo"), missing),
            ("setext-eof.md", "Todo\n===", Some("Todo"), State::Empty),
            ("plain-cr.txt", "\r\rx\r", None, State::Content),
            (
                "cr-blank-lines.md",
                "## Todo\r \r  ## Later\n",
                Some("Todo"),
                State::Empty,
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
                "indented-heading.typ",
                "ab\n\n  = Todo\nx\n",
                Some("Todo"),
                missing,
            ),
            (
                "deep.typ",
                "======= Todo\nx\n",
                Some("Todo"),
                State::Content,
            ),
            ("typst-cr.typ", "= Todo\rx\r", Some("Todo"), State::Content),
            (
                "bom.md",
                "\u{feff}## Todo\nx\n",
                Some("Todo"),
                State::Content,
            ),
        ];
        for (name, text, section, expected) in cases {
            let path = directory.join(name);
            fs::write(&path, text).expect("note");
            assert_eq!(
                read_with_kind(&path, Kind::of(&path), section),
                expected,
                "{name}"
            );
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
        assert_eq!(
            read_with_kind(&path, Kind::of(&path), Some("Todo")),
            State::Content
        );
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
