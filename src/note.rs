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
use std::sync::{Mutex, PoisonError};

use memchr::memchr2;

/// The dialect for `path`. Only `.md`, `.markdown`, and `.typ` are markup.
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
    let mut partial_ascii = true;
    let mut ascii_mode = true;
    let mut skip_next_lf = false;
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
            &mut skip_next_lf,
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

fn handle_chunk(
    scan: &mut Scan<'_>,
    partial: &mut Vec<u8>,
    partial_ascii: &mut bool,
    ascii_mode: &mut bool,
    input: &[u8],
    skip_next_lf: &mut bool,
) -> Result<Option<State>, ()> {
    // A CR at the end of the last chunk may be half of a CRLF pair. Its LF
    // would otherwise read as a blank line in this chunk.
    let chunk = if *skip_next_lf {
        *skip_next_lf = false;
        match input.first() {
            Some(b'\n') => input.get(1..).unwrap_or(&[]),
            _ => input,
        }
    } else {
        input
    };
    if scan.pending.is_empty()
        && chunk.iter().all(|byte| is_ascii_ws(*byte))
        && partial.iter().all(|byte| is_ascii_ws(*byte))
    {
        // Keep the trailing whitespace as the next line's start, so a
        // whitespace run crossing the chunk boundary keeps its indent.
        // Blank lines are skipped here, so this path is off while a setext
        // candidate is pending: a blank line would discard it.
        match chunk
            .iter()
            .rposition(|byte| *byte == b'\n' || *byte == b'\r')
        {
            Some(index) => {
                partial.clear();
                let rest = chunk.get(index.saturating_add(1)..).unwrap_or(&[]);
                partial.extend_from_slice(rest);
                *skip_next_lf = chunk.last() == Some(&b'\r');
            }
            None => partial.extend_from_slice(chunk),
        }
        return Ok(None);
    }
    let chunk_ascii = *ascii_mode && chunk.is_ascii();
    if *ascii_mode && !chunk_ascii {
        *ascii_mode = false;
    }
    process_chunk(
        scan,
        partial,
        partial_ascii,
        chunk,
        chunk_ascii,
        skip_next_lf,
    )
}

fn process_chunk(
    scan: &mut Scan<'_>,
    partial: &mut Vec<u8>,
    partial_ascii: &mut bool,
    chunk: &[u8],
    chunk_ascii: bool,
    skip_next_lf: &mut bool,
) -> Result<Option<State>, ()> {
    let mut pos = 0_usize;
    while pos < chunk.len() {
        let rest = chunk.get(pos..).unwrap_or(&[]);
        let Some(found) = memchr2(b'\r', b'\n', rest) else {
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
        if chunk.get(end) == Some(&b'\r') {
            if chunk.get(pos) == Some(&b'\n') {
                pos = pos.saturating_add(1);
            } else if chunk.get(pos).is_none() {
                *skip_next_lf = true;
            }
        }
    }
    let rest = chunk.get(pos..).unwrap_or(&[]);
    partial.extend_from_slice(rest);
    if !chunk_ascii {
        *partial_ascii = false;
    }
    Ok(None)
}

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
pub fn presence(text: &str, kind: Kind, section: Option<&str>) -> State {
    let mut scan = Scan::new(kind, section);
    let mut start = 0_usize;
    while start < text.len() {
        let rest = text.get(start..).unwrap_or("");
        let Some(found) = memchr2(b'\r', b'\n', rest.as_bytes()) else {
            if let Some(state) = scan.line(rest) {
                return state;
            }
            break;
        };
        let end = start.saturating_add(found);
        let line = text.get(start..end).unwrap_or("");
        if let Some(state) = scan.line(line) {
            return state;
        }
        start = end.saturating_add(1);
        if text.as_bytes().get(end) == Some(&b'\r')
            && text.as_bytes().get(start) == Some(&b'\n')
        {
            start = start.saturating_add(1);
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
type FenceRunAscii<'a> = (u8, usize, &'a [u8]);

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
        if !self.pending.is_empty() {
            if self.kind == Kind::Markdown
                && self.fence.is_none()
                && let Some(depth) = setext_depth(line)
            {
                let title = take(&mut self.pending);
                return self.heading(depth, &title);
            }
            self.pending.clear();
            if self.level.is_some() {
                return Some(State::Content);
            }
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
        } else if !self.pending.is_empty() && self.level.is_some() {
            // The pending line is content in the found section, and an
            // invalid line cannot be its setext underline, which is ASCII.
            Ok(Some(State::Content))
        } else {
            from_utf8(line)
                .ok()
                .map_or(Err(()), |text| Ok(self.line(text)))
        }
    }

    fn line_ascii(&mut self, mut line: &[u8]) -> Option<State> {
        if self.first {
            self.first = false;
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        if self.name.is_none() {
            return match line.first() {
                Some(byte) if !is_ascii_ws(*byte) => Some(State::Content),
                _ => (!is_blank_ascii(line)).then_some(State::Content),
            };
        }
        if !self.kind.markup() {
            return Some(State::Problem(Problem::MissingHeading));
        }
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
        if self.fence_line_ascii(line) {
            return None;
        }
        if self.fence.is_none()
            && let Some((depth, title)) = parse_heading_ascii(line, self.kind)
        {
            let text = from_utf8(title).ok()?;
            return self.heading(depth, text);
        }
        if self.kind == Kind::Markdown
            && self.fence.is_none()
            && is_setext_candidate_ascii(line)
        {
            let text = from_utf8(trim_ascii(line)).ok()?;
            self.pending.push_str(text);
            return None;
        }
        if self.level.is_some() && !is_blank_ascii(line) {
            return Some(State::Content);
        }
        None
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

    fn fence_line_ascii(&mut self, line: &[u8]) -> bool {
        let Some(run) = fence_run_ascii(line) else {
            return false;
        };
        match self.fence.take() {
            Some(open) => self.close_fence_ascii(open, run),
            None => self.open_fence_ascii(run),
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

    fn close_fence_ascii(
        &mut self,
        open: Fence,
        run: FenceRunAscii<'_>,
    ) -> bool {
        let (marker, len, rest) = run;
        let closes = open.marker == marker
            && len >= open.len
            && rest.iter().all(|byte| is_ascii_ws(*byte));
        self.fence = (!closes).then_some(open);
        closes
    }

    fn open_fence_ascii(&mut self, run: FenceRunAscii<'_>) -> bool {
        let (marker, len, rest) = run;
        if marker == b'`' && rest.contains(&b'`') {
            return false;
        }
        self.fence = Some(Fence { marker, len });
        true
    }

    /// The settled state when the first byte alone decides this line.
    /// `Fallthrough` means the full fence and heading checks need to run.
    fn first_byte_decides(&self, line: &[u8]) -> FirstByte {
        let Some(first) = line.first().copied() else {
            return FirstByte::Fallthrough;
        };
        if self.kind == Kind::Markdown {
            // Any Markdown line could be a setext title, and the line after
            // it decides whether it was content or a heading.
            return FirstByte::Fallthrough;
        }
        if self.level.is_some()
            && !is_ascii_ws(first)
            && !matches!(first, b'#' | b'=' | b'`' | b'~')
        {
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

fn fence_run_ascii(line: &[u8]) -> Option<FenceRunAscii<'_>> {
    let trimmed = trim_ascii_start(line);
    let marker = *trimmed.first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let len = trimmed.iter().take_while(|byte| **byte == marker).count();
    if len < 3 {
        return None;
    }
    Some((marker, len, trimmed.get(len..)?))
}

/// The depth of a setext underline: `=` gives level 1 and `-` gives level 2.
/// Up to three leading spaces and trailing whitespace are allowed.
fn setext_depth(line: &str) -> Option<usize> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = line.get(indent..)?;
    let marker = *rest.as_bytes().first()?;
    if marker != b'=' && marker != b'-' {
        return None;
    }
    let run = rest.bytes().take_while(|byte| *byte == marker).count();
    let after = rest.get(run..)?;
    if !after.trim().is_empty() {
        return None;
    }
    Some(if marker == b'=' { 1 } else { 2 })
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
    if line.trim().is_empty() {
        return false;
    }
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return false;
    }
    if line
        .get(indent..)
        .is_some_and(|rest| rest.starts_with('\t'))
    {
        return false;
    }
    setext_depth(line).is_none()
}

fn is_setext_candidate_ascii(line: &[u8]) -> bool {
    if line.first().is_none_or(|byte| is_ascii_ws(*byte))
        && is_blank_ascii(line)
    {
        return false;
    }
    let indent = line.iter().take_while(|byte| **byte == b' ').count();
    if indent > 3 {
        return false;
    }
    if matches!(line.get(indent), Some(b'\t')) {
        return false;
    }
    setext_depth_ascii(line).is_none()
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

fn parse_heading_ascii(line: &[u8], kind: Kind) -> Option<(usize, &[u8])> {
    let (trimmed, marker) = match kind {
        Kind::Markdown => {
            let indent = line.iter().take_while(|byte| **byte == b' ').count();
            if indent > 3 {
                return None;
            }
            (line.get(indent..)?, b'#')
        }
        Kind::Typst => {
            if matches!(line.first(), Some(b' ' | b'\t')) {
                return None;
            }
            (line, b'=')
        }
        Kind::Plain => return None,
    };
    let depth = trimmed.iter().take_while(|byte| **byte == marker).count();
    if depth == 0 || (matches!(kind, Kind::Markdown) && depth > 6) {
        return None;
    }
    let after = trimmed.get(depth..)?;
    if after.is_empty() {
        return Some((depth, b"".as_slice()));
    }
    if !matches!(after.first(), Some(b' ' | b'\t')) {
        return None;
    }
    let text = if matches!(kind, Kind::Markdown) {
        strip_closing_hashes_ascii(trim_ascii(after))
    } else {
        trim_ascii(after)
    };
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
    fn setext_headings_match_and_end_sections() {
        let cases = [
            (
                "Todo\n===\nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            (
                "Todo\n---\nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            ("Todo\n=\nx\n", Kind::Markdown, Some("Todo"), State::Content),
            ("Todo\n-\nx\n", Kind::Markdown, Some("Todo"), State::Content),
            ("Todo\n===\n", Kind::Markdown, Some("Todo"), State::Empty),
            (
                "  Todo\n  ===   \nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            (
                "Text before\n\nTodo\n---\nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            (
                "## Todo\nLater\n---\nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Empty,
            ),
            (
                "## Todo\nLater\n---\nx\n",
                Kind::Markdown,
                Some("Later"),
                State::Content,
            ),
            (
                "Todo\n===\nLater\n---\nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            (
                "Todo\n===\nLater\n===\nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Empty,
            ),
            (
                "Todo\n---\n### Nested\nx\n",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
        ];
        for (text, kind, section, expected) in cases {
            assert_eq!(presence(text, kind, section), expected, "{text:?}");
        }
    }

    #[test]
    fn setext_lookalikes_are_not_headings() {
        let missing = State::Problem(Problem::MissingHeading);
        let cases = [
            ("Todo\n\n===\nx\n", Kind::Markdown),
            ("    Todo\n===\nx\n", Kind::Markdown),
            ("Todo\n    ===\nx\n", Kind::Markdown),
            ("===\nx\n", Kind::Markdown),
            ("\n---\nx\n", Kind::Markdown),
            ("Todo\n===\nx\n", Kind::Typst),
            ("Todo\n===\nx\n", Kind::Plain),
        ];
        for (text, kind) in cases {
            assert_eq!(
                presence(text, kind, Some("Todo")),
                missing,
                "{text:?} {kind:?}"
            );
        }
        // Typst `=` headings keep their old meaning.
        assert_eq!(
            presence("== Todo\n= Later\nx\n", Kind::Typst, Some("Todo")),
            State::Empty
        );
        assert_eq!(
            presence("= Todo\rx\r", Kind::Typst, Some("Todo")),
            State::Content
        );
    }

    #[test]
    fn fenced_code_hides_setext_lookalikes() {
        let missing = State::Problem(Problem::MissingHeading);
        let cases = [
            ("```\nTodo\n===\nx\n```\nTodo\n---\ny\n", State::Content),
            ("```\nTodo\n===\nx\n", missing),
            ("~~~\nTodo\n---\nx\n~~~\n", missing),
            ("Todo\n```\n===\n```\n===\n", missing),
            ("Todo\n===\n```\nLater\n---\n```\n", State::Content),
            ("## Todo\n```\ncode\n```\n", State::Content),
        ];
        for (text, expected) in cases {
            assert_eq!(
                presence(text, Kind::Markdown, Some("Todo")),
                expected,
                "{text:?}"
            );
        }
    }

    #[test]
    fn duplicate_and_empty_headings_end_a_setext_section() {
        let cases = [
            ("Todo\n---\nTodo\n---\nx\n", State::Empty),
            ("Todo\n===\n\nTodo\n===\nx\n", State::Empty),
            ("## Todo\n\n## Todo\nx\n", State::Empty),
            ("Todo\n---\n## Other\nx\n", State::Empty),
            ("Todo\n===\n\n#\n", State::Empty),
            ("Todo\n---\n##\n", State::Empty),
            ("\n===\nTodo\n---\nx\n", State::Content),
        ];
        for (text, expected) in cases {
            assert_eq!(
                presence(text, Kind::Markdown, Some("Todo")),
                expected,
                "{text:?}"
            );
        }
    }

    #[test]
    fn crlf_and_cr_only_lines_read_the_same() {
        let cases = [
            (
                "Todo\r\n===\r\nx\r\n",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            (
                "Todo\r\n---\r\n",
                Kind::Markdown,
                Some("Todo"),
                State::Empty,
            ),
            (
                "## Todo\r\nLater\r\n---\r\nx\r\n",
                Kind::Markdown,
                Some("Todo"),
                State::Empty,
            ),
            (
                "Todo\r===\rx\r",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            ("Todo\r---\r", Kind::Markdown, Some("Todo"), State::Empty),
            (
                "## Todo\rLater\r---\rx\r",
                Kind::Markdown,
                Some("Todo"),
                State::Empty,
            ),
            (
                "Todo\r===\rLater\r---\rx\r",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            (
                "Todo\r---\r\rx\r",
                Kind::Markdown,
                Some("Todo"),
                State::Content,
            ),
            ("\r\rx\r", Kind::Plain, None, State::Content),
            ("## Todo\rx", Kind::Markdown, Some("Todo"), State::Content),
        ];
        for (text, kind, section, expected) in cases {
            assert_eq!(presence(text, kind, section), expected, "{text:?}");
        }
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
                "crlf-empty.md",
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
                "pending-before-invalid buffer {size}"
            );
        }
    }
}
