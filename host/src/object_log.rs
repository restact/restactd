//! The append-only object index log (#2357): one checksummed JSON record per line, after a header
//! naming the file's epoch and how many bytes were written with it.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::path_set::PathSet;
use crate::store::{object_index_error, sync_dir, write_atomic};

pub(crate) const OBJECT_LOG_FILE: &str = "objects.log";

const FORMAT: &str = "restact-objects/1";
const PATHS_PER_LINE: usize = 1000;
/// Longer than any header this module writes.
const HEADER_PROBE: u64 = 128;
/// Eight hex digits and the space.
const FRAME: usize = 9;
pub(crate) const FOLD_SLACK: u64 = 1024 * 1024;

/// One record: paths added and paths deleted, applied together. An empty list is left out, and a writer
/// never sends both empty, or a path in both.
#[derive(Serialize)]
pub(crate) struct Change<'a> {
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub add: &'a [&'a str],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub del: &'a [&'a str],
}

impl<'a> Change<'a> {
    pub(crate) fn add(paths: &'a [&'a str]) -> Self {
        Change { add: paths, del: &[] }
    }

    pub(crate) fn del(paths: &'a [&'a str]) -> Self {
        Change { add: &[], del: paths }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: String,
    epoch: String,
    /// Bytes after the header that were written with it, so none of them can be a torn append.
    base: u64,
}

#[derive(Deserialize)]
struct Str<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<'a> {
    #[serde(borrow, default)]
    add: Vec<Str<'a>>,
    #[serde(borrow, default)]
    del: Vec<Str<'a>>,
}

/// The record in `json`; `None` if it is not an object naming at least one path, none both ways.
fn parse_record(json: &[u8]) -> Option<Record<'_>> {
    // The derived impl would also read an array.
    if json.first() != Some(&b'{') {
        return None;
    }
    let record: Record<'_> = serde_json::from_slice(json).ok()?;
    if record.add.is_empty() && record.del.is_empty() {
        return None;
    }
    if !record.add.is_empty() && !record.del.is_empty() {
        let added: HashSet<&str> = record.add.iter().map(|p| p.0.as_ref()).collect();
        if record.del.iter().any(|p| added.contains(p.0.as_ref())) {
            return None;
        }
    }
    Some(record)
}

/// One path named by a record, and whether it was added.
type Op<'a> = (Cow<'a, str>, bool);

/// How far into one file a view has read.
#[derive(Clone)]
struct Seen {
    epoch: String,
    end: u64,
    /// The last line applied, by start and SHA-256, if it lies past the base: a base line never changes.
    last: Option<(u64, [u8; 32])>,
}

#[derive(Clone, Default)]
pub(crate) struct LogView {
    pub paths: PathSet,
    seen: Option<Seen>,
    /// What the live paths would take as one `add` line each.
    live: u64,
    /// The end of the base, plus the base again and [`FOLD_SLACK`].
    grown_above: u64,
}

/// What a view knows beside its paths: `live`, `grown_above`, and the epoch, end and last line read.
#[cfg(test)]
pub(crate) type ViewMarks = (u64, u64, Option<(String, u64, Option<(u64, [u8; 32])>)>);

impl LogView {
    #[cfg(test)]
    pub(crate) fn marks(&self) -> ViewMarks {
        let seen = self.seen.as_ref().map(|s| (s.epoch.clone(), s.end, s.last));
        (self.live, self.grown_above, seen)
    }

    pub(crate) fn tail(&self) -> LogTail {
        let epoch = self.seen.as_ref().map(|s| s.epoch.clone());
        LogTail { epoch, end: self.seen.as_ref().map_or(0, |s| s.end) }
    }

    /// Take in the line this process appended at `tail`, as a catch-up would, without reading it.
    /// `false`, with nothing changed, if the view has moved since or the file was written whole.
    pub(crate) fn applied(&mut self, tail: &LogTail, change: &Change<'_>, appended: &Appended) -> bool {
        let (Some(line), Some(seen)) = (&appended.line, &self.seen) else { return false };
        if tail.epoch.as_deref() != Some(seen.epoch.as_str()) || tail.end != seen.end {
            return false;
        }
        for p in change.add {
            self.apply(Cow::Borrowed(p), true);
        }
        for p in change.del {
            self.apply(Cow::Borrowed(p), false);
        }
        // The position moves last, as in `resume`: a view that stopped halfway reads the line again.
        if let Some(seen) = &mut self.seen {
            seen.last = Some((seen.end, Sha256::digest(line).into()));
            seen.end += line.len() as u64;
        }
        true
    }

    /// One path of a record, keeping `live` with the set.
    fn apply(&mut self, path: Cow<'_, str>, add: bool) {
        if !add {
            if self.paths.remove(path.as_ref()) {
                self.live -= line_cost(&path);
            }
        } else if !self.paths.contains(path.as_ref()) {
            self.live += line_cost(&path);
            self.paths.insert(path.into_owned());
        }
    }

    /// The file length past which a fold is due: dead lines dominate it, or what was appended has
    /// outgrown the base (ADR-0218 D9).
    pub(crate) fn fold_above(&self) -> u64 {
        self.live.saturating_mul(2).saturating_add(FOLD_SLACK).min(self.grown_above)
    }
}

pub(crate) struct CatchUp {
    pub bytes_read: u64,
    /// The set was rebuilt rather than updated.
    #[cfg(test)]
    pub reloaded: bool,
    /// The last line is incomplete or fails its checksum, and was left out.
    pub torn: bool,
}

#[derive(Clone)]
pub(crate) struct LogTail {
    /// The epoch of the file read; `None` if there was none.
    epoch: Option<String>,
    end: u64,
}

impl LogTail {
    /// Where the next record goes.
    pub(crate) fn end(&self) -> u64 {
        self.end
    }
}

fn frame(json: &[u8]) -> Vec<u8> {
    let mut line = format!("{:08x} ", crc32fast::hash(json)).into_bytes();
    line.extend_from_slice(json);
    line.push(b'\n');
    line
}

/// The checksum a line claims, and what follows it.
fn split_frame(line: &[u8]) -> Option<(u32, &[u8])> {
    let (head, rest) = line.split_at_checked(FRAME)?;
    let hex = head.strip_suffix(b" ")?;
    if !hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some((u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?, rest))
}

/// The JSON of a whole line, newline included; `None` if it is not one.
fn unframe(line: &[u8]) -> Option<&[u8]> {
    let (crc, json) = split_frame(line.strip_suffix(b"\n")?)?;
    (crc32fast::hash(json) == crc).then_some(json)
}

/// Whether a bad line starts with a whole record and goes on: no interrupted write looks like that,
/// but a damaged newline does.
fn runs_past_a_record(line: &[u8]) -> bool {
    let Some((crc, rest)) = split_frame(line) else { return false };
    let mut values = serde_json::Deserializer::from_slice(rest).into_iter::<IgnoredAny>();
    let whole = matches!(values.next(), Some(Ok(_)));
    let end = values.byte_offset();
    whole && end < rest.len() && crc32fast::hash(&rest[..end]) == crc
}

/// The header on the first line of `buf`, with that line's length.
fn parse_header(buf: &[u8]) -> Option<(Header, usize)> {
    let line = buf.split_inclusive(|b| *b == b'\n').next()?;
    let json = unframe(line)?;
    let header: Header = serde_json::from_slice(json).ok()?;
    let hex = header.epoch.len() == 32 && header.epoch.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (header.format == FORMAT && hex).then_some((header, line.len()))
}

fn damaged(path: &Path, at: u64) -> io::Error {
    object_index_error(
        io::ErrorKind::InvalidData,
        format!(
            "{} is damaged at byte {at}; the object index cannot be read and the file was left untouched",
            path.display()
        ),
    )
}

fn unreadable(path: &Path, e: &io::Error) -> io::Error {
    object_index_error(e.kind(), format!("{} cannot be read ({e}); the file was left untouched", path.display()))
}

/// Read the records in `buf`, which starts at file offset `at`, into `ops` and move `seen` past them.
/// A bad last line that starts at or after `base_end` is torn (`true`); any other bad line is damage.
fn scan<'a>(
    path: &Path,
    buf: &'a [u8],
    mut at: u64,
    base_end: u64,
    seen: &mut Seen,
    ops: &mut Vec<Op<'a>>,
) -> io::Result<bool> {
    let mut lines = buf.split_inclusive(|b| *b == b'\n').peekable();
    let mut last = None;
    let mut torn = false;
    while let Some(line) = lines.next() {
        let Some(json) = unframe(line) else {
            if lines.peek().is_none() && at >= base_end && !runs_past_a_record(line) {
                torn = true;
                break;
            }
            return Err(damaged(path, at));
        };
        // A right checksum means the line was written whole, so bad JSON is never a torn write.
        let record = parse_record(json).ok_or_else(|| damaged(path, at))?;
        ops.extend(record.add.into_iter().map(|p| (p.0, true)));
        ops.extend(record.del.into_iter().map(|p| (p.0, false)));
        if at >= base_end {
            last = Some((at, line));
        }
        at += line.len() as u64;
        seen.end = at;
    }
    if let Some((start, line)) = last {
        seen.last = Some((start, Sha256::digest(line).into()));
    }
    Ok(torn)
}

/// What a live path counts towards [`wants_fold`]: its JSON length and the rest of its own `add` line.
fn line_cost(path: &str) -> u64 {
    struct Count(u64);
    impl Write for Count {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0 += b.len() as u64;
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(20);
    // A string into a counter cannot fail.
    let _ = serde_json::to_writer(&mut count, path);
    count.0
}

/// Read no further than `len`, taken before the read: a writer may replace the tail while it runs,
/// and reading on would join two versions of the file.
pub(crate) fn read_at_most(file: &mut fs::File, len: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    Read::by_ref(file).take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Rebuild the view from a whole file.
fn load(path: &Path, file: &mut fs::File, view: &mut LogView) -> io::Result<CatchUp> {
    let len = file.metadata().map_err(|e| unreadable(path, &e))?.len();
    let buf = file.seek(SeekFrom::Start(0)).and_then(|_| read_at_most(file, len)).map_err(|e| unreadable(path, &e))?;
    let (header, header_len) = parse_header(&buf).ok_or_else(|| damaged(path, 0))?;
    let base_end = (header_len as u64).saturating_add(header.base);
    if (buf.len() as u64) < base_end {
        return Err(damaged(path, buf.len() as u64));
    }
    let mut seen = Seen { epoch: header.epoch, end: header_len as u64, last: None };
    let mut ops = Vec::new();
    let torn = scan(path, &buf[header_len..], header_len as u64, base_end, &mut seen, &mut ops)?;
    // Stable, so the last op of each path stays last; the set is then built once from sorted input.
    ops.sort_by(|a, b| a.0.cmp(&b.0));
    let mut ops = ops.into_iter().peekable();
    let mut live = 0;
    let mut paths = Vec::new();
    while let Some((p, add)) = ops.next() {
        if add && ops.peek().is_none_or(|next| next.0 != p) {
            live += line_cost(&p);
            paths.push(p.into_owned());
        }
    }
    let grown_above = base_end.saturating_add(header.base).saturating_add(FOLD_SLACK);
    *view = LogView { paths: paths.into_iter().collect(), seen: Some(seen), live, grown_above };
    Ok(CatchUp {
        bytes_read: buf.len() as u64,
        #[cfg(test)]
        reloaded: true,
        torn,
    })
}

/// Apply what follows the view's end. `Err` holds the bytes read before finding that the file no
/// longer continues from the view.
fn resume(path: &Path, file: &mut fs::File, view: &mut LogView) -> io::Result<Result<CatchUp, u64>> {
    let Some(mut seen) = view.seen.clone() else { return Ok(Err(0)) };
    let len = file.metadata().map_err(|e| unreadable(path, &e))?.len();
    if len < seen.end {
        return Ok(Err(0));
    }
    let head = read_at_most(file, len.min(HEADER_PROBE)).map_err(|e| unreadable(path, &e))?;
    if parse_header(&head).is_none_or(|(h, _)| h.epoch != seen.epoch) {
        return Ok(Err(head.len() as u64));
    }
    let start = seen.last.map_or(seen.end, |(start, _)| start);
    let buf = file
        .seek(SeekFrom::Start(start))
        .and_then(|_| read_at_most(file, len - start))
        .map_err(|e| unreadable(path, &e))?;
    let read = (head.len() + buf.len()) as u64;
    let Some((last, rest)) = buf.split_at_checked((seen.end - start) as usize) else { return Ok(Err(read)) };
    if seen.last.is_some_and(|(_, hash)| hash != <[u8; 32]>::from(Sha256::digest(last))) {
        return Ok(Err(read));
    }
    let mut ops = Vec::new();
    let from = seen.end;
    let torn = scan(path, rest, from, 0, &mut seen, &mut ops)?;
    for (p, add) in ops {
        view.apply(p, add);
    }
    view.seen = Some(seen);
    Ok(Ok(CatchUp {
        bytes_read: read,
        #[cfg(test)]
        reloaded: false,
        torn,
    }))
}

/// Bring `view` up to the file, reading only what is new when the file continues from it.
/// A damaged file is an object-index fault, and then neither it nor the view changes.
pub(crate) fn catch_up(path: &Path, view: &mut LogView) -> io::Result<CatchUp> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let done = CatchUp {
                bytes_read: 0,
                #[cfg(test)]
                reloaded: view.seen.is_some(),
                torn: false,
            };
            *view = LogView::default();
            return Ok(done);
        }
        Err(e) => return Err(unreadable(path, &e)),
    };
    match resume(path, &mut file, view)? {
        Ok(done) => Ok(done),
        Err(read) => {
            let mut done = load(path, &mut file, view)?;
            done.bytes_read += read;
            Ok(done)
        }
    }
}

/// One record, with its newline.
pub(crate) fn encode_line(change: &Change<'_>) -> io::Result<Vec<u8>> {
    Ok(frame(&serde_json::to_vec(change)?))
}

/// A whole file holding `paths`, under a new epoch.
pub(crate) fn encode(paths: &[&str]) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    for chunk in paths.chunks(PATHS_PER_LINE) {
        body.extend(encode_line(&Change::add(chunk))?);
    }
    let mut epoch = [0u8; 16];
    getrandom::fill(&mut epoch).map_err(|e| io::Error::other(format!("no randomness for the object index: {e}")))?;
    let header = Header {
        format: FORMAT.to_string(),
        epoch: format!("{:032x}", u128::from_be_bytes(epoch)),
        base: body.len() as u64,
    };
    let mut file = frame(&serde_json::to_vec(&header)?);
    file.append(&mut body);
    Ok(file)
}

/// A failed append whose cut-back also failed: the line may or may not be in the file.
#[derive(Debug)]
struct AppendInDoubt(String);

impl std::fmt::Display for AppendInDoubt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AppendInDoubt {}

pub(crate) fn is_append_in_doubt(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<AppendInDoubt>())
}

/// How the next append on this thread fails: on its write, then also on the cut-back; `whole` puts the
/// whole line in the file before the write fails, as a failed sync would.
#[cfg(test)]
pub(crate) fn set_append_fault(write: bool, cut: bool, whole: bool) {
    APPEND_FAULT.set((write, cut, whole));
}

#[cfg(test)]
thread_local! {
    static APPEND_FAULT: std::cell::Cell<(bool, bool, bool)> = const { std::cell::Cell::new((false, false, false)) };
}

fn write_line(file: &mut fs::File, line: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if APPEND_FAULT.get().0 {
        let landed = if APPEND_FAULT.get().2 { line.len() } else { line.len() / 2 };
        file.write_all(&line[..landed])?;
        return Err(io::Error::other("injected index write failure"));
    }
    // One `write_all` of the whole line: readers do not take the lock.
    file.write_all(line)?;
    file.sync_data()
}

fn cut_back(file: &fs::File, end: u64) -> io::Result<()> {
    #[cfg(test)]
    if APPEND_FAULT.get().1 {
        return Err(io::Error::other("injected index cut-back failure"));
    }
    file.set_len(end)?;
    file.sync_data()
}

#[cfg(test)]
type Hook = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    static AFTER_APPEND: std::cell::Cell<Option<Hook>> = const { std::cell::Cell::new(None) };
}

/// Run `hook` once this thread's next appended line is in the file, before the writer goes on.
#[cfg(test)]
pub(crate) fn set_after_append(hook: Hook) {
    AFTER_APPEND.set(Some(hook));
}

/// What one append wrote.
pub(crate) struct Appended {
    #[cfg_attr(not(test), allow(dead_code))]
    pub bytes: u64,
    /// The line added; `None` when the file was written whole.
    line: Option<Vec<u8>>,
}

#[cfg(test)]
pub(crate) fn append(path: &Path, tail: LogTail, change: &Change<'_>) -> io::Result<u64> {
    append_line(path, tail, change).map(|a| a.bytes)
}

/// Write one change at `tail` and sync it. The caller holds the exclusive lock and has just caught up;
/// the view is not touched.
pub(crate) fn append_line(path: &Path, tail: LogTail, change: &Change<'_>) -> io::Result<Appended> {
    if tail.epoch.is_none() {
        // There is nothing to delete from a file that is not there.
        let bytes = encode(change.add)?;
        #[cfg(test)]
        if APPEND_FAULT.get().0 {
            return Err(io::Error::other("injected index write failure"));
        }
        write_atomic(path, &bytes)?;
        // Later appends sync only the file, so a lost name here would lose them all; the record is in
        // place, so warn and do not refuse.
        if let Some(Err(e)) = path.parent().map(sync_dir) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "warning: the new {} may not survive a power loss: {e}",
                path.display()
            );
        }
        return Ok(Appended { bytes: bytes.len() as u64, line: None });
    }
    let line = encode_line(change)?;
    let mut file = fs::OpenOptions::new().write(true).open(path)?;
    let len = file.metadata()?.len();
    if len < tail.end {
        return Err(io::Error::other(format!("{} is shorter than what was read from it", path.display())));
    }
    if len > tail.end {
        file.set_len(tail.end)?;
    }
    file.seek(SeekFrom::Start(tail.end))?;
    if let Err(e) = write_line(&mut file, &line) {
        return Err(match cut_back(&file, tail.end) {
            Ok(()) => e,
            Err(cut) => io::Error::new(
                e.kind(),
                AppendInDoubt(format!("appending to {} failed ({e}), and so did undoing it ({cut})", path.display())),
            ),
        });
    }
    #[cfg(test)]
    if let Some(hook) = AFTER_APPEND.take() {
        hook();
    }
    Ok(Appended { bytes: line.len() as u64, line: Some(line) })
}

/// Whether the file is worth rewriting.
pub(crate) fn wants_fold(view: &LogView) -> bool {
    view.tail().end > view.fold_above()
}

/// Replace the file with one holding only the live paths, returning its length.
pub(crate) fn fold(path: &Path, view: &LogView) -> io::Result<u64> {
    let paths: Vec<&str> = view.paths.iter().map(String::as_str).collect();
    let bytes = encode(&paths)?;
    write_atomic(path, &bytes)?;
    Ok(bytes.len() as u64)
}
