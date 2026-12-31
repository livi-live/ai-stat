//! Reading the agent CLIs' log folders. Everything here is read-only. A missing
//! file is treated as empty; one that exists but cannot be read is reported.

use crate::files;
use ruzstd::decoding::StreamingDecoder;
use serde_json::Value;
use std::fs::{self, DirEntry, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Folders that exist but could not be listed, until someone asks about them.
/// A shared list saves passing one through every reader.
static UNREADABLE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn unreadable(dir: &Path, error: &io::Error) {
    if error.kind() != io::ErrorKind::NotFound {
        if let Ok(mut failed) = UNREADABLE.lock() {
            failed.push(dir.to_path_buf());
        }
    }
}

/// Did listing any folder at or below `root` fail? Each failure is told once.
pub fn take_unreadable(root: &Path) -> bool {
    let Ok(mut failed) = UNREADABLE.lock() else {
        return false;
    };
    let before = failed.len();
    failed.retain(|dir| !dir.starts_with(root));
    failed.len() < before
}

/// Directory entries sorted by name, so results do not depend on the order the
/// file system happens to return (Node sorts them too).
pub fn list(dir: &Path) -> Vec<DirEntry> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            unreadable(dir, &e);
            return Vec::new();
        }
    };
    let mut entries: Vec<DirEntry> = entries
        .filter_map(|entry| entry.map_err(|e| unreadable(dir, &e)).ok())
        .collect();
    entries.sort_by_key(DirEntry::file_name);
    entries
}

/// Sub-folders only (symlinks are not followed).
pub fn subdirs(dir: &Path) -> impl Iterator<Item = DirEntry> {
    list(dir)
        .into_iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
}

/// All files below `root`, at most six folders deep.
pub fn walk(root: &Path) -> Vec<PathBuf> {
    fn visit(dir: &Path, depth: u32, found: &mut Vec<PathBuf>) {
        if depth > 6 {
            return;
        }
        for entry in list(dir) {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                visit(&entry.path(), depth + 1, found);
            } else {
                found.push(entry.path());
            }
        }
    }
    let mut found = Vec::new();
    visit(root, 0, &mut found);
    found
}

/// The longest line read; a longer one is skipped.
const LONGEST_LINE: usize = 16 << 20;
/// The most read from one log, counted after decompression.
const MOST_BYTES: u64 = 2 << 30;
/// The largest file read whole.
const MOST_WHOLE: u64 = 64 << 20;

fn too_large(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{what} is too large"))
}

/// A reader that fails once more than `left` bytes have come out of it.
struct Capped<'a, R> {
    input: R,
    left: &'a mut u64,
}

impl<R: Read> Read for Capped<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buffer)?;
        *self.left = self
            .left
            .checked_sub(n as u64)
            .ok_or_else(|| too_large("the file"))?;
        Ok(n)
    }
}

/// What carries over from one compressed frame to the next.
struct Lines {
    line: Vec<u8>,
    longest: usize,
    left: u64,
    /// A line was skipped for its length.
    skipped: bool,
    /// The rest of a skipped line is still to come.
    discarding: bool,
}

/// Pass each finished line of `input` to `visit`. What follows the last newline
/// stays in `state.line`.
fn split_lines(
    input: impl Read,
    state: &mut Lines,
    visit: &mut impl FnMut(&[u8]),
) -> io::Result<()> {
    let mut reader = BufReader::new(Capped {
        input,
        left: &mut state.left,
    });
    let line = &mut state.line;
    loop {
        // One byte more than allowed, to tell a line that is too long.
        let room = (state.longest + 1 - line.len()) as u64;
        if (&mut reader).take(room).read_until(b'\n', line)? == 0 {
            return Ok(());
        }
        if state.discarding {
            state.discarding = !line.ends_with(b"\n");
            line.clear();
        } else if line.len() > state.longest {
            state.skipped = true;
            state.discarding = !line.ends_with(b"\n");
            line.clear();
        } else if line.ends_with(b"\n") {
            visit(line);
            line.clear(); // reuse the buffer instead of allocating per line
        }
    }
}

/// Call `visit` with each line, decompressing `.zst` files on the way. Nothing
/// is written to disk. The flag is false for the last line if it has no newline,
/// as happens while it is being written. A link is not followed. Past the
/// limits the result is an error, after the lines within them were visited.
fn for_each_line(file: &Path, visit: impl FnMut(&[u8], bool)) -> io::Result<()> {
    for_each_line_within(file, LONGEST_LINE, MOST_BYTES, visit)
}

fn for_each_line_within(
    file: &Path,
    longest: usize,
    most: u64,
    mut visit: impl FnMut(&[u8], bool),
) -> io::Result<()> {
    let handle = files::open(file, OpenOptions::new().read(true))?;
    let mut state = Lines {
        line: Vec::new(),
        longest,
        left: most,
        skipped: false,
        discarding: false,
    };
    let mut finished = |l: &[u8]| visit(l, true);
    if file.extension().is_some_and(|e| e == "zst") {
        let mut input = BufReader::new(handle);
        // A file may hold several compressed frames, one after another.
        while !input.fill_buf()?.is_empty() {
            let frame = StreamingDecoder::new(&mut input)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            split_lines(frame, &mut state, &mut finished)?;
        }
    } else {
        split_lines(handle, &mut state, &mut finished)?;
    }
    if !state.line.is_empty() {
        visit(&state.line, false);
    }
    if state.skipped {
        return Err(too_large("a line"));
    }
    Ok(())
}

/// Call `visit` for each line of a JSON-lines file that holds a JSON object,
/// among those `wanted` accepts.
///
/// One line is in memory at a time: session logs can be hundreds of megabytes.
/// Returns true if the file is damaged: it could not be read to the end, or a
/// finished line is not JSON.
pub fn for_each_object_where(
    file: &Path,
    wanted: impl Fn(&str) -> bool,
    mut visit: impl FnMut(Value),
) -> bool {
    let mut damaged = false;
    let read = for_each_line(file, |bytes, finished| {
        let line = String::from_utf8_lossy(bytes);
        if line.trim().is_empty() || !wanted(&line) {
            return;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(value) if value.is_object() => visit(value),
            Ok(_) => {}
            Err(_) => damaged |= finished,
        }
    });
    damaged || read.is_err_and(|e| e.kind() != io::ErrorKind::NotFound)
}

/// `for_each_object_where` for every line.
pub fn for_each_object(file: &Path, visit: impl FnMut(Value)) -> bool {
    for_each_object_where(file, |_| true, visit)
}

/// Call `visit` with each line of a text log. An unreadable file has none.
pub fn for_each_text_line(file: &Path, mut visit: impl FnMut(&str)) {
    let _ = for_each_line(file, |bytes, _| visit(&String::from_utf8_lossy(bytes)));
}

/// A whole (small) JSON file, `Null` if there is none to be had. The flag is
/// true if the file is there but could not be read or parsed.
pub fn read_json(file: &Path) -> (Value, bool) {
    match read_whole(file) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => (value, false),
            Err(_) => (Value::Null, true),
        },
        Err(e) => (Value::Null, e.kind() != io::ErrorKind::NotFound),
    }
}

/// A small file, whole: at most `MOST_WHOLE` bytes, and not through a link.
fn read_whole(file: &Path) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    files::open(file, OpenOptions::new().read(true))?
        .take(MOST_WHOLE + 1)
        .read_to_end(&mut content)?;
    if content.len() as u64 > MOST_WHOLE {
        return Err(too_large("the file"));
    }
    Ok(content)
}

/// A small file as text, under the same rules as `read_json`.
pub fn read_text(file: &Path) -> io::Result<String> {
    String::from_utf8(read_whole(file)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The file's last-modified time, as a fallback when a log has no timestamps.
pub fn modified(file: &Path) -> Option<jiff::Timestamp> {
    jiff::Timestamp::try_from(fs::metadata(file).ok()?.modified().ok()?).ok()
}

/// Creation time if the file system records it, else last-modified.
pub fn created(file: &Path) -> Option<jiff::Timestamp> {
    let created = fs::metadata(file).ok()?.created().ok();
    created
        .and_then(|t| jiff::Timestamp::try_from(t).ok())
        .filter(|&t| t != jiff::Timestamp::UNIX_EPOCH)
        .or_else(|| modified(file))
}

/// A Zstandard frame made of one uncompressed block, so that tests need no
/// compressor.
#[cfg(test)]
pub(crate) fn zstd_frame(content: &[u8]) -> Vec<u8> {
    assert!(content.len() < 128 * 1024);
    // Magic number, frame header descriptor, window descriptor (2 MiB).
    let mut out = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x58];
    // Block header: last block, type "raw", size.
    let header = ((content.len() as u32) << 3) | 1;
    out.extend_from_slice(&header.to_le_bytes()[..3]);
    out.extend_from_slice(content);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::testing::TempDir;

    fn read(dir: &TempDir, name: &str) -> (Vec<String>, bool) {
        let mut seen = Vec::new();
        let damaged = for_each_object(&dir.path().join(name), |o| seen.push(o.to_string()));
        (seen, damaged)
    }

    #[test]
    fn reads_plain_and_compressed_files_alike() {
        let dir = TempDir::new("logs-zst");
        let text = "{\"a\":1}\n{\"a\":2}\n";
        dir.raw("p.jsonl", text);
        // Two frames, the split falling inside a line.
        let mut packed = zstd_frame(&text.as_bytes()[..11]);
        packed.extend(zstd_frame(&text.as_bytes()[11..]));
        std::fs::write(dir.path().join("c.jsonl.zst"), packed).unwrap();
        assert_eq!(read(&dir, "p.jsonl"), read(&dir, "c.jsonl.zst"));
        assert_eq!(read(&dir, "p.jsonl").0.len(), 2);
    }

    #[test]
    fn reads_compressed_blocks_and_notices_truncation() {
        use ruzstd::encoding::{compress_to_vec, CompressionLevel};
        let dir = TempDir::new("logs-blocks");
        let text: String = (0..200)
            .map(|n| format!("{{\"line\":{n},\"words\":\"the same words again\"}}\n"))
            .collect();
        let packed = compress_to_vec(text.as_bytes(), CompressionLevel::Fastest);
        assert!(packed.len() < text.len() / 2, "really compressed");
        std::fs::write(dir.path().join("whole.jsonl.zst"), &packed).unwrap();
        let (seen, damaged) = read(&dir, "whole.jsonl.zst");
        assert_eq!((seen.len(), damaged), (200, false));

        // Cut inside the compressed data.
        std::fs::write(
            dir.path().join("cut.jsonl.zst"),
            &packed[..packed.len() / 2],
        )
        .unwrap();
        assert!(read(&dir, "cut.jsonl.zst").1);

        // Good lines, then a frame that stops short: keep them and say so.
        let mut tail = zstd_frame(b"{\"a\":1}\n");
        tail.extend_from_slice(&packed[..packed.len() / 2]);
        std::fs::write(dir.path().join("tail.jsonl.zst"), tail).unwrap();
        let (seen, damaged) = read(&dir, "tail.jsonl.zst");
        assert!(damaged);
        assert_eq!(seen.first().map(String::as_str), Some("{\"a\":1}"));
    }

    // Windows may report a file listed as a folder as "not found".
    #[cfg(unix)]
    #[test]
    fn an_unreadable_folder_is_told_apart_from_a_missing_one() {
        let dir = TempDir::new("logs-folders");
        dir.raw("file", "");
        assert!(list(&dir.path().join("missing")).is_empty());
        assert!(!take_unreadable(dir.path()));
        // Listing a file fails for a reason other than not being there.
        assert!(list(&dir.path().join("file")).is_empty());
        assert!(take_unreadable(dir.path()));
        assert!(!take_unreadable(dir.path()), "told once");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_read() {
        let dir = TempDir::new("logs-link");
        dir.raw("target.jsonl", "{\"a\":1}\n");
        for name in ["link.jsonl", "link.jsonl.zst", "link.json"] {
            std::os::unix::fs::symlink(dir.path().join("target.jsonl"), dir.path().join(name))
                .unwrap();
        }
        assert_eq!(read(&dir, "link.jsonl"), (Vec::new(), true));
        assert_eq!(read(&dir, "link.jsonl.zst"), (Vec::new(), true));
        assert_eq!(
            read_json(&dir.path().join("link.json")),
            (Value::Null, true)
        );
        assert!(read_text(&dir.path().join("link.json")).is_err());
        let mut lines = 0;
        for_each_text_line(&dir.path().join("link.jsonl"), |_| lines += 1);
        assert_eq!(lines, 0);
    }

    #[test]
    fn long_lines_are_skipped_and_reading_stops_at_the_limit() {
        let dir = TempDir::new("logs-limits");
        let text = "short\n0123456789abcdef\nlast\n0123456789abcdef";
        dir.raw("p.log", text);
        let packed = zstd_frame(text.as_bytes());
        std::fs::write(dir.path().join("c.log.zst"), packed).unwrap();
        let within = |name: &str, longest, most| {
            let mut seen = Vec::new();
            let read = for_each_line_within(&dir.path().join(name), longest, most, |l, _| {
                seen.push(String::from_utf8_lossy(l).trim_end().to_string());
            });
            (seen, read.is_err())
        };
        for name in ["p.log", "c.log.zst"] {
            assert_eq!(
                within(name, 8, 1000),
                (vec!["short".into(), "last".into()], true)
            );
            assert_eq!(within(name, 100, 1000).0.len(), 4);
            assert!(!within(name, 100, 1000).1);
            // Exactly the size of the file is allowed; one byte less is not.
            assert!(!within(name, 100, text.len() as u64).1);
            assert!(within(name, 100, text.len() as u64 - 1).1);
        }
    }

    #[test]
    fn the_tail_of_a_long_line_in_a_later_frame_is_discarded() {
        let dir = TempDir::new("logs-long-frames");
        // The long line spans three frames; its end would pass for a record.
        let mut packed = zstd_frame(b"first\n0123456789");
        packed.extend(zstd_frame(b"abc"));
        packed.extend(zstd_frame(b"tail\nlast\n"));
        std::fs::write(dir.path().join("c.log.zst"), packed).unwrap();
        let mut seen = Vec::new();
        let read = for_each_line_within(&dir.path().join("c.log.zst"), 8, 1000, |l, _| {
            seen.push(String::from_utf8_lossy(l).into_owned());
        });
        assert!(read.is_err());
        assert_eq!(seen, ["first\n", "last\n"]);
    }

    #[test]
    fn tells_damage_from_a_line_being_written() {
        let dir = TempDir::new("logs-damage");
        dir.raw("writing.jsonl", "{\"a\":1}\n{\"a\":");
        dir.raw("bad.jsonl", "{\"a\":\n{\"a\":1}\n");
        dir.raw("corrupt.jsonl.zst", "this is not zstd");
        assert_eq!(
            read(&dir, "writing.jsonl"),
            (vec!["{\"a\":1}".into()], false)
        );
        assert!(read(&dir, "bad.jsonl").1);
        assert!(read(&dir, "corrupt.jsonl.zst").1);
        assert!(!read(&dir, "missing.jsonl").1);
    }
}
