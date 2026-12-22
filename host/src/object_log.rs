//! The append-only object index log (#2357): one checksummed JSON record per line, after a header
//! naming the file's epoch and how many bytes were written with it.
// Task 3 removes this allow, when `FsStore` uses the module.
#![cfg_attr(not(test), allow(dead_code))]

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::store::{object_index_error, write_atomic};

pub(crate) const OBJECT_LOG_FILE: &str = "objects.log";

const FORMAT: &str = "restact-objects/1";
const PATHS_PER_LINE: usize = 1000;
/// Longer than any header this module writes.
const HEADER_PROBE: u64 = 128;
/// Eight hex digits and the space.
const FRAME: usize = 9;
const FOLD_SLACK: u64 = 1024 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Change<'a> {
    Add(&'a [&'a str]),
    Del(&'a [&'a str]),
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
#[serde(rename_all = "lowercase")]
enum Record<'a> {
    #[serde(borrow)]
    Add(Vec<Str<'a>>),
    #[serde(borrow)]
    Del(Vec<Str<'a>>),
}

/// One path named by a record, and whether it was added.
type Op<'a> = (Cow<'a, str>, bool);

/// How far into one file a view has read.
#[derive(Clone)]
struct Seen {
    epoch: String,
    end: u64,
    last_start: u64,
    last_crc: u32,
}

#[derive(Clone, Default)]
pub(crate) struct LogView {
    pub paths: Arc<BTreeSet<String>>,
    seen: Option<Seen>,
    /// What the live paths would take as one `add` line each.
    live: u64,
}

impl LogView {
    pub(crate) fn tail(&self) -> LogTail {
        LogTail { exists: self.seen.is_some(), end: self.seen.as_ref().map_or(0, |s| s.end) }
    }
}

pub(crate) struct CatchUp {
    pub bytes_read: u64,
    /// The set was rebuilt rather than updated.
    pub reloaded: bool,
    /// The last line is incomplete or fails its checksum, and was left out.
    pub torn: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct LogTail {
    exists: bool,
    end: u64,
}

fn frame(json: &[u8]) -> Vec<u8> {
    let mut line = format!("{:08x} ", crc32fast::hash(json)).into_bytes();
    line.extend_from_slice(json);
    line.push(b'\n');
    line
}

/// The JSON and checksum of a whole line, newline included; `None` if it is not one.
fn unframe(line: &[u8]) -> Option<(&[u8], u32)> {
    let body = line.strip_suffix(b"\n")?;
    let (head, json) = body.split_at_checked(FRAME)?;
    let hex = head.strip_suffix(b" ")?;
    if !hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let crc = u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
    (crc32fast::hash(json) == crc).then_some((json, crc))
}

/// The header on the first line of `buf`, with that line's length and checksum.
fn parse_header(buf: &[u8]) -> Option<(Header, usize, u32)> {
    let line = buf.split_inclusive(|b| *b == b'\n').next()?;
    let (json, crc) = unframe(line)?;
    let header: Header = serde_json::from_slice(json).ok()?;
    let hex = header.epoch.len() == 32 && header.epoch.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (header.format == FORMAT && hex).then_some((header, line.len(), crc))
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
    while let Some(line) = lines.next() {
        let Some((json, crc)) = unframe(line) else {
            if lines.peek().is_none() && at >= base_end {
                return Ok(true);
            }
            return Err(damaged(path, at));
        };
        // A right checksum means the line was written whole, so bad JSON is never a torn write.
        match serde_json::from_slice::<Record<'a>>(json).map_err(|_| damaged(path, at))? {
            Record::Add(paths) => ops.extend(paths.into_iter().map(|p| (p.0, true))),
            Record::Del(paths) => ops.extend(paths.into_iter().map(|p| (p.0, false))),
        }
        seen.last_start = at;
        seen.last_crc = crc;
        at += line.len() as u64;
        seen.end = at;
    }
    Ok(false)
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

/// Rebuild the view from a whole file.
fn load(path: &Path, file: &mut fs::File, view: &mut LogView) -> io::Result<CatchUp> {
    let mut buf = Vec::new();
    file.seek(SeekFrom::Start(0)).and_then(|_| file.read_to_end(&mut buf)).map_err(|e| unreadable(path, &e))?;
    let (header, header_len, crc) = parse_header(&buf).ok_or_else(|| damaged(path, 0))?;
    let base_end = (header_len as u64).saturating_add(header.base);
    if (buf.len() as u64) < base_end {
        return Err(damaged(path, buf.len() as u64));
    }
    let mut seen = Seen { epoch: header.epoch, end: header_len as u64, last_start: 0, last_crc: crc };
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
    *view = LogView { paths: Arc::new(paths.into_iter().collect()), seen: Some(seen), live };
    Ok(CatchUp { bytes_read: buf.len() as u64, reloaded: true, torn })
}

/// Apply what follows the view's last line. `None` if the file no longer continues from it.
fn resume(path: &Path, file: &mut fs::File, view: &mut LogView) -> io::Result<Option<CatchUp>> {
    let Some(mut seen) = view.seen.clone() else { return Ok(None) };
    let len = file.metadata().map_err(|e| unreadable(path, &e))?.len();
    if len < seen.end {
        return Ok(None);
    }
    let mut head = Vec::new();
    Read::by_ref(file).take(HEADER_PROBE).read_to_end(&mut head).map_err(|e| unreadable(path, &e))?;
    if parse_header(&head).is_none_or(|(h, ..)| h.epoch != seen.epoch) {
        return Ok(None);
    }
    let mut buf = Vec::new();
    file.seek(SeekFrom::Start(seen.last_start))
        .and_then(|_| file.read_to_end(&mut buf))
        .map_err(|e| unreadable(path, &e))?;
    let last_len = (seen.end - seen.last_start) as usize;
    let Some((last, rest)) = buf.split_at_checked(last_len) else { return Ok(None) };
    if unframe(last).is_none_or(|(_, crc)| crc != seen.last_crc) {
        return Ok(None);
    }
    let mut ops = Vec::new();
    let from = seen.end;
    let torn = scan(path, rest, from, 0, &mut seen, &mut ops)?;
    if !ops.is_empty() {
        let paths = Arc::make_mut(&mut view.paths);
        for (p, add) in ops {
            if !add {
                if paths.remove(p.as_ref()) {
                    view.live -= line_cost(&p);
                }
            } else if !paths.contains(p.as_ref()) {
                view.live += line_cost(&p);
                paths.insert(p.into_owned());
            }
        }
    }
    view.seen = Some(seen);
    Ok(Some(CatchUp { bytes_read: (head.len() + buf.len()) as u64, reloaded: false, torn }))
}

/// Bring `view` up to the file, reading from its last applied line when the file continues from it.
/// A damaged file is an object-index fault, and then neither it nor the view changes.
pub(crate) fn catch_up(path: &Path, view: &mut LogView) -> io::Result<CatchUp> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let reloaded = view.seen.is_some();
            *view = LogView::default();
            return Ok(CatchUp { bytes_read: 0, reloaded, torn: false });
        }
        Err(e) => return Err(unreadable(path, &e)),
    };
    match resume(path, &mut file, view)? {
        Some(done) => Ok(done),
        None => load(path, &mut file, view),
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
        body.extend(encode_line(&Change::Add(chunk))?);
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

/// Write one change at `tail` and sync it, returning the bytes written. The caller holds the exclusive
/// lock and has just caught up; the view is not touched.
pub(crate) fn append(path: &Path, tail: LogTail, change: &Change<'_>) -> io::Result<u64> {
    if !tail.exists {
        let paths: &[&str] = match change {
            Change::Add(paths) => paths,
            Change::Del(_) => &[],
        };
        let bytes = encode(paths)?;
        write_atomic(path, &bytes)?;
        return Ok(bytes.len() as u64);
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
    // One `write_all` of the whole line: readers do not take the lock.
    if let Err(e) = file.write_all(&line).and_then(|()| file.sync_data()) {
        return Err(match file.set_len(tail.end).and_then(|()| file.sync_data()) {
            Ok(()) => e,
            Err(cut) => io::Error::new(
                e.kind(),
                AppendInDoubt(format!("appending to {} failed ({e}), and so did undoing it ({cut})", path.display())),
            ),
        });
    }
    Ok(line.len() as u64)
}

/// Whether dead lines are worth rewriting away. Creates alone never are.
pub(crate) fn wants_fold(view: &LogView) -> bool {
    view.tail().end > view.live.saturating_mul(2).saturating_add(FOLD_SLACK)
}

/// Replace the file with one holding only the live paths, returning its length.
pub(crate) fn fold(path: &Path, view: &LogView) -> io::Result<u64> {
    let paths: Vec<&str> = view.paths.iter().map(String::as_str).collect();
    let bytes = encode(&paths)?;
    write_atomic(path, &bytes)?;
    Ok(bytes.len() as u64)
}
