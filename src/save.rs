//! Saving edited metadata and markers into a WAV file, and renaming it.
//!
//! A save writes a whole new file next to the original, reads it back, and
//! compares its audio with the original's byte for byte; only then does the
//! new file take the original's place, in one step. However a save ends,
//! the original is either untouched or fully replaced. Where the audio can
//! stay at its place in the file, and the disk can share it between the two,
//! as a Mac's can, the new file starts out as a clone and only what is
//! around the audio is written: there is nothing to copy or compare.

use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use crate::audio::Coded;
use crate::edit::Edits;
use crate::tags::{self, Block, Kind};
use crate::wav::{self, Chunk, Marker, Wav};

/// What to write in place of each kind of chunk the editor handles. `None`
/// keeps the file's own, byte for byte.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Changes {
    pub bext: Option<Vec<u8>>,
    pub ixml: Option<String>,
    /// An empty list drops the chunk.
    pub info: Option<Vec<([u8; 4], String)>>,
    /// Written as a `cue ` chunk, even when empty, so that removing every
    /// marker sticks.
    pub markers: Option<Vec<Marker>>,
    /// Each tag changed, as read and as edited: in a WAV file its ID3v2 and
    /// GUANO, and in any other every kind lofty writes.
    pub tags: Vec<(Block, Block)>,
    /// What a WAV file's own chunks held when it was read: they must hold it
    /// still, as each is written whole and would undo another program's
    /// changes.
    pub read: Option<Box<Edits>>,
}

const BLOCK: usize = 1 << 20;

/// How long a file has to have been left alone to be saved into.
const SETTLED: Duration = Duration::from_secs(5);

/// Refuses a file written to moments ago. A program still recording into
/// it would go on writing to the file a save replaces, and what it wrote
/// from then on would be lost.
pub fn settled(path: &Path) -> Result<(), String> {
    let (_, modified) = stamp(path)?;
    match modified.elapsed() {
        Ok(since) if since < SETTLED => Err(
            "another program wrote to the file moments ago and may not be done: save again in a few seconds"
                .into(),
        ),
        _ => Ok(()),
    }
}

/// A file's size and when it was last written to.
fn stamp(path: &Path) -> Result<(u64, SystemTime), String> {
    fs::metadata(path)
        .and_then(|m| Ok((m.len(), m.modified()?)))
        .map_err(|e| format!("cannot open: {e}"))
}

pub fn save(path: &Path, changes: &Changes, progress: &AtomicU32) -> Result<(), String> {
    // Through a link, the file it points at is the one to change: the new
    // file would take the link's place and leave that one as it was.
    let target = path
        .is_symlink()
        .then(|| fs::canonicalize(path))
        .transpose()
        .map_err(|e| format!("cannot open: {e}"))?;
    let path = target.as_deref().unwrap_or(path);
    let temp = temp_path(path);
    // Only ever a save of ours that was cut off.
    let _ = fs::remove_file(&temp);
    let before = stamp(path)?;
    // One that is locked or read-only says so before anything is copied: a
    // copy of a locked file is locked too, and could not be cleared away.
    OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("the file is locked or read-only: {e}"))?;
    let written = (|| {
        let mut original = File::open(path).map_err(|e| format!("cannot open: {e}"))?;
        match wav::parse(&mut original) {
            Ok(w) => {
                if changes.read.as_ref().is_some_and(|read| !read.still_in(&w)) {
                    return Err(tags::changed_since());
                }
                let tags = TagChunks::new(path, &w, changes)?;
                let shared = clone(path, &temp);
                let copied = write(&mut original, &w, changes, &tags, &temp, shared, progress)?;
                verify(&mut original, &w, changes, &tags, &temp, copied, progress)?;
            }
            Err(wav::Error::NotWav) => coded(path, changes, &temp, progress)?,
            Err(e) => return Err(e.to_string()),
        }
        keep_attributes(path, &temp)?;
        // What something else wrote meanwhile may not be in the new file.
        if stamp(path)? != before {
            return Err("the file changed while it was being saved, so it was left alone".into());
        }
        Ok(())
    })();
    let placed = written.and_then(|()| {
        fs::rename(&temp, path).map_err(|e| format!("cannot put the new file in place: {e}"))
    });
    if placed.is_err() {
        let _ = fs::remove_file(&temp);
    }
    progress.store(1000, Ordering::Relaxed);
    placed
}

/// Tags written into a copy of a file other than WAV. Only lofty writes
/// those but FLAC's, so the copy's audio, packet by packet, must be the
/// original's, and its tags read back as edited.
fn coded(path: &Path, changes: &Changes, temp: &Path, progress: &AtomicU32) -> Result<(), String> {
    if let Some(head) = tags::flac_head(path, &changes.tags)? {
        return flac(path, changes, &head, temp, progress);
    }
    fs::copy(path, temp).map_err(|e| format!("cannot write the new file: {e}"))?;
    tags::write(temp, &changes.tags)?;
    let wrong =
        |what: &str| format!("the new file came out wrong ({what}), so nothing was changed");
    if !same_packets(path, temp).map_err(|e| wrong(&e))? {
        return Err(wrong("audio"));
    }
    tags::came_out(temp, &changes.tags).map_err(|e| wrong(&e))
}

/// A copy of the FLAC file at `path` with `head` for its metadata. Its audio
/// is the original's byte for byte, and where the new metadata takes as much
/// room as the old, and the disk can, its very blocks.
fn flac(
    path: &Path,
    changes: &Changes,
    head: &tags::FlacHead,
    temp: &Path,
    progress: &AtomicU32,
) -> Result<(), String> {
    let failed = |e: io::Error| format!("cannot write the new file: {e}");
    let wrong =
        |what: &str| format!("the new file came out wrong ({what}), so nothing was changed");
    let mut original = File::open(path).map_err(|e| format!("cannot open: {e}"))?;
    let audio = head.old.end..original.metadata().map_err(failed)?.len();
    let start = head.old.start + head.new.len() as u64;
    if start == audio.start && clone(path, temp) {
        (|| -> io::Result<()> {
            let mut file = OpenOptions::new().write(true).open(temp)?;
            file.seek(SeekFrom::Start(head.old.start))?;
            file.write_all(&head.new)
        })()
        .map_err(failed)?;
    } else {
        (|| -> io::Result<()> {
            let file = OpenOptions::new().write(true).create_new(true).open(temp)?;
            let mut out = Out {
                file: BufWriter::with_capacity(BLOCK, file),
                at: 0,
            };
            out.stream(&mut original, &(0..head.old.start), None)?;
            out.put(&head.new)?;
            out.stream(&mut original, &audio, Some(progress))?;
            out.file.flush()
        })()
        .map_err(failed)?;
        let mut copy = File::open(temp).map_err(|e| wrong(&e.to_string()))?;
        let copied = start..start + (audio.end - audio.start);
        let same = same_bytes(&mut original, &audio, &mut copy, &copied, progress);
        if !same.map_err(|e| wrong(&e.to_string()))? {
            return Err(wrong("audio"));
        }
    }
    tags::came_out(temp, &changes.tags).map_err(|e| wrong(&e))
}

/// Makes `to` a copy of `from` that shares its blocks, where the disk can do
/// that: in no time and no room, however big the file.
#[cfg(target_os = "macos")]
fn clone(from: &Path, to: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = |p: &Path| CString::new(p.as_os_str().as_bytes());
    let (Ok(from), Ok(to)) = (path(from), path(to)) else {
        return false;
    };
    // SAFETY: both are valid, nul-terminated paths.
    unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) == 0 }
}

#[cfg(not(target_os = "macos"))]
fn clone(_from: &Path, _to: &Path) -> bool {
    false
}

fn same_packets(a: &Path, b: &Path) -> Result<bool, String> {
    let (mut a, mut b) = (Coded::open(a)?, Coded::open(b)?);
    loop {
        match (a.raw_packet()?, b.raw_packet()?) {
            (None, None) => return Ok(true),
            (x, y) if x == y => {}
            _ => return Ok(false),
        }
    }
}

/// The bodies of the WAV chunks tags go in, for each tag changed: `None`
/// keeps the file's own, and an empty one drops it.
struct TagChunks {
    id3: Option<Vec<u8>>,
    /// `id3 ` or `ID3 `, as the file has it.
    id3_id: [u8; 4],
    guano: Option<String>,
}

impl TagChunks {
    fn new(path: &Path, w: &Wav, changes: &Changes) -> Result<Self, String> {
        let id3_id = w
            .chunks
            .iter()
            .find(|c| is_id3(&c.id))
            .map_or(*b"id3 ", |c| c.id);
        let mut chunks = Self {
            id3: None,
            id3_id,
            guano: None,
        };
        for (saved, edited) in &changes.tags {
            match saved.kind {
                Kind::Id3v2 => chunks.id3 = Some(tags::wav_id3_bytes(path, saved, edited)?),
                Kind::Guano => {
                    let now = tags::guano(w.guano.as_deref().unwrap_or_default());
                    if !tags::matches(Some(&now), saved) {
                        return Err(tags::changed_since());
                    }
                    chunks.guano = Some(tags::guano_text(edited)?);
                }
                _ => return Err(format!("{} is not kept in WAV files", saved.title())),
            }
        }
        Ok(chunks)
    }
}

fn is_id3(id: &[u8; 4]) -> bool {
    id == b"id3 " || id == b"ID3 "
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.soundcheck-save"))
}

/// The file being written, and how far into it.
struct Out {
    file: BufWriter<File>,
    at: u64,
}

impl Out {
    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.at += bytes.len() as u64;
        Ok(())
    }

    fn chunk(&mut self, id: &[u8; 4], body: &[u8]) -> io::Result<()> {
        self.put(id)?;
        self.put(&(body.len() as u32).to_le_bytes())?;
        self.put(body)?;
        if body.len() % 2 == 1 {
            self.put(&[0])?;
        }
        Ok(())
    }

    /// `body` of `from` under `id`, streamed. `wide` writes the size as
    /// RF64's placeholder, the real one going in `ds64`.
    fn copy(
        &mut self,
        from: &mut File,
        id: &[u8; 4],
        body: &Range<u64>,
        wide: bool,
        progress: Option<&AtomicU32>,
    ) -> io::Result<()> {
        let len = body.end - body.start;
        let size = if wide {
            u32::MAX
        } else {
            u32::try_from(len).unwrap_or(u32::MAX)
        };
        self.put(id)?;
        self.put(&size.to_le_bytes())?;
        self.stream(from, body, progress)?;
        if len % 2 == 1 {
            self.put(&[0])?;
        }
        Ok(())
    }

    /// The audio's header, and past its `len` bytes, which are there.
    fn pass(&mut self, len: u64, wide: bool) -> io::Result<()> {
        let size = if wide {
            u32::MAX
        } else {
            u32::try_from(len).unwrap_or(u32::MAX)
        };
        self.put(b"data")?;
        self.put(&size.to_le_bytes())?;
        self.file.seek(SeekFrom::Current(len as i64))?;
        self.at += len;
        if len % 2 == 1 {
            self.put(&[0])?;
        }
        Ok(())
    }

    /// The bytes `body` of `from`. Copying the audio is the first half of a
    /// save's progress, reading it back the second.
    fn stream(
        &mut self,
        from: &mut File,
        body: &Range<u64>,
        progress: Option<&AtomicU32>,
    ) -> io::Result<()> {
        let len = body.end - body.start;
        from.seek(SeekFrom::Start(body.start))?;
        let mut block = vec![0; BLOCK];
        let mut left = len;
        while left > 0 {
            let n = left.min(BLOCK as u64) as usize;
            from.read_exact(&mut block[..n])?;
            self.put(&block[..n])?;
            left -= n as u64;
            if let Some(progress) = progress {
                let done = (len - left) as f64 / len as f64;
                progress.store((done * 500.0) as u32, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

fn list_type(from: &mut File, chunk: &Chunk) -> io::Result<[u8; 4]> {
    let mut kind = [0; 4];
    if chunk.body.end - chunk.body.start >= 4 {
        from.seek(SeekFrom::Start(chunk.body.start))?;
        from.read_exact(&mut kind)?;
    }
    Ok(kind)
}

fn body_of(from: &mut File, chunk: &Chunk) -> io::Result<Vec<u8>> {
    from.seek(SeekFrom::Start(chunk.body.start))?;
    let mut body = Vec::new();
    from.take(chunk.body.end - chunk.body.start)
        .read_to_end(&mut body)?;
    Ok(body)
}

/// Which of the edited chunks have been written.
#[derive(Default)]
struct Written {
    bext: bool,
    ixml: bool,
    info: bool,
    markers: bool,
    id3: bool,
    guano: bool,
}

/// Writes the new file, over the clone of the original at `temp` if it is
/// `shared`, and says whether any audio was copied.
fn write(
    original: &mut File,
    w: &Wav,
    changes: &Changes,
    tags: &TagChunks,
    temp: &Path,
    shared: bool,
    progress: &AtomicU32,
) -> Result<bool, String> {
    let failed = |e: io::Error| format!("cannot write the new file: {e}");
    let file = OpenOptions::new()
        .write(true)
        .create_new(!shared)
        .open(temp)
        .map_err(failed)?;
    let mut copied = false;
    let mut out = Out {
        file: BufWriter::with_capacity(BLOCK, file),
        at: 0,
    };
    let wide = w.container != "WAV";
    let magic: &[u8; 4] = match w.container {
        "RF64" => b"RF64",
        "BW64" => b"BW64",
        _ => b"RIFF",
    };
    // The file's own INFO entries and marks, so that whatever an edit left
    // alone goes back as it was stored.
    let mut stored_info = Vec::new();
    let mut stored_marks = wav::StoredMarks::default();
    for chunk in &w.chunks {
        let kind = match &chunk.id {
            b"cue " => *b"cue ",
            b"LIST" => list_type(original, chunk).map_err(failed)?,
            _ => continue,
        };
        if !matches!(&kind, b"cue " | b"INFO" | b"adtl") {
            continue;
        }
        let body = body_of(original, chunk).map_err(failed)?;
        match &kind {
            b"cue " => stored_marks.add_cue(&body),
            b"INFO" => stored_info
                .extend(wav::subchunks(&body[4..]).map(|(id, entry)| (id, entry.to_vec()))),
            _ => stored_marks.add_adtl(&body[4..]),
        }
    }
    let mut done = Written::default();
    let put = |out: &mut Out, done: &mut Written, what: &str| -> io::Result<()> {
        match what {
            "bext" if !done.bext => {
                done.bext = true;
                if let Some(bext) = &changes.bext {
                    out.chunk(b"bext", bext)?;
                }
            }
            "iXML" if !done.ixml => {
                done.ixml = true;
                if let Some(ixml) = &changes.ixml {
                    out.chunk(b"iXML", ixml.as_bytes())?;
                }
            }
            "INFO" if !done.info => {
                done.info = true;
                if let Some(info) = changes.info.as_ref().filter(|i| !i.is_empty()) {
                    out.chunk(b"LIST", &wav::info_body(info, &stored_info))?;
                }
            }
            "cue " if !done.markers => {
                done.markers = true;
                if let Some(markers) = &changes.markers {
                    let (cue, adtl) = wav::mark_bodies(markers, &stored_marks);
                    out.chunk(b"cue ", &cue)?;
                    if let Some(adtl) = adtl {
                        out.chunk(b"LIST", &adtl)?;
                    }
                }
            }
            "id3" if !done.id3 => {
                done.id3 = true;
                if let Some(id3) = tags.id3.as_ref().filter(|b| !b.is_empty()) {
                    out.chunk(&tags.id3_id, id3)?;
                }
            }
            "guan" if !done.guano => {
                done.guano = true;
                if let Some(guano) = tags.guano.as_ref().filter(|t| !t.is_empty()) {
                    out.chunk(b"guan", guano.as_bytes())?;
                }
            }
            _ => {}
        }
        Ok(())
    };

    let has_bext = w.chunks.iter().any(|c| &c.id == b"bext");
    (|| -> io::Result<()> {
        out.put(magic)?;
        out.put(&u32::MAX.to_le_bytes())?;
        out.put(b"WAVE")?;
        if wide {
            out.chunk(b"ds64", &[0; 28])?;
        }
        for chunk in &w.chunks {
            // Every INFO list, cue chunk and adtl list is read into the
            // one edited, so the first takes the edit and the rest go; of
            // bext and iXML only the first was read, and a second stays.
            let replaced = match &chunk.id {
                b"ds64" => Some(None),
                b"bext" if changes.bext.is_some() && !done.bext => Some(Some("bext")),
                b"iXML" if changes.ixml.is_some() && !done.ixml => Some(Some("iXML")),
                b"cue " if changes.markers.is_some() => Some(Some("cue ")),
                id if is_id3(id) && tags.id3.is_some() && !done.id3 => Some(Some("id3")),
                b"guan" if tags.guano.is_some() && !done.guano => Some(Some("guan")),
                b"LIST" => match &list_type(original, chunk)? {
                    b"INFO" if changes.info.is_some() => Some(Some("INFO")),
                    // Written along with the cue points.
                    b"adtl" if changes.markers.is_some() => Some(None),
                    _ => None,
                },
                _ => None,
            };
            match replaced {
                Some(Some(what)) => put(&mut out, &mut done, what)?,
                Some(None) => {}
                None if &chunk.id == b"data" => {
                    // A Broadcast WAV header belongs before the audio.
                    if !has_bext {
                        put(&mut out, &mut done, "bext")?;
                    }
                    let len = chunk.body.end - chunk.body.start;
                    if shared && out.at + 8 == chunk.body.start && len > 0 {
                        out.pass(len, wide)?;
                    } else {
                        copied = true;
                        out.copy(original, b"data", &chunk.body, wide, Some(progress))?;
                    }
                }
                None => out.copy(original, &chunk.id, &chunk.body, false, None)?,
            }
        }
        // Whatever the file had no chunk of goes after the audio.
        for what in ["INFO", "cue ", "iXML", "id3", "guan"] {
            put(&mut out, &mut done, what)?;
        }
        out.file.flush()
    })()
    .map_err(failed)?;

    let total = out.at;
    let mut file = out.file.into_inner().map_err(|e| failed(e.into_error()))?;
    let data = w.data.end - w.data.start;
    (|| -> io::Result<()> {
        if wide {
            file.seek(SeekFrom::Start(20))?;
            file.write_all(&(total - 8).to_le_bytes())?;
            file.write_all(&data.to_le_bytes())?;
            file.write_all(&(data / w.frame_bytes() as u64).to_le_bytes())?;
        } else {
            let size = u32::try_from(total - 8)
                .map_err(|_| io::Error::other("too big for a RIFF file"))?;
            file.seek(SeekFrom::Start(4))?;
            file.write_all(&size.to_le_bytes())?;
        }
        // A clone may have been longer.
        file.set_len(total)?;
        file.sync_all()
    })()
    .map_err(failed)?;
    Ok(copied)
}

/// Reads the new file back: its audio must be the original's to the byte,
/// or where it was if none was `copied`, and each edited chunk must read as
/// what was meant to go in.
fn verify(
    original: &mut File,
    w: &Wav,
    changes: &Changes,
    tags: &TagChunks,
    temp: &Path,
    copied: bool,
    progress: &AtomicU32,
) -> Result<(), String> {
    let wrong =
        |what: &str| format!("the new file came out wrong ({what}), so nothing was changed");
    let mut copy = File::open(temp).map_err(|e| wrong(&e.to_string()))?;
    let c = wav::parse(&mut copy).map_err(|e| wrong(&e.to_string()))?;
    if (c.container, c.sample_rate, c.channels, c.kind)
        != (w.container, w.sample_rate, w.channels, w.kind)
    {
        return Err(wrong("format"));
    }
    let same = if copied {
        same_bytes(original, &w.data, &mut copy, &c.data, progress)
    } else {
        Ok(c.data == w.data)
    };
    if !same.map_err(|e| wrong(&e.to_string()))? {
        return Err(wrong("audio"));
    }
    let raw = |b: &Option<wav::Bext>| b.as_ref().map(|b| b.raw.clone());
    let bext = changes.bext.clone().or_else(|| raw(&w.bext));
    let markers = changes.markers.clone().or_else(|| w.cues.clone());
    let info = changes.info.clone().unwrap_or_else(|| w.info.clone());
    let ixml = changes.ixml.as_deref().or(w.ixml.as_deref()).map(str::trim);
    if raw(&c.bext) != bext {
        return Err(wrong("Broadcast WAV"));
    }
    if c.cues != markers {
        return Err(wrong("markers"));
    }
    if c.info != info {
        return Err(wrong("RIFF INFO"));
    }
    if c.ixml.as_deref() != ixml {
        return Err(wrong("iXML"));
    }
    let guano = match &tags.guano {
        Some(text) if text.is_empty() => None,
        Some(text) => Some(text.trim().to_owned()),
        None => w.guano.clone(),
    };
    if c.guano != guano {
        return Err(wrong("GUANO"));
    }
    if let Some((_, edited)) = changes.tags.iter().find(|(s, _)| s.kind == Kind::Id3v2) {
        let back = tags::wav_id3(temp).map_err(|e| wrong(&e))?;
        if !tags::matches(back.as_ref(), edited) {
            return Err(wrong("ID3"));
        }
    }
    Ok(())
}

fn same_bytes(
    a: &mut File,
    a_range: &Range<u64>,
    b: &mut File,
    b_range: &Range<u64>,
    progress: &AtomicU32,
) -> io::Result<bool> {
    let len = a_range.end - a_range.start;
    if b_range.end - b_range.start != len {
        return Ok(false);
    }
    a.seek(SeekFrom::Start(a_range.start))?;
    b.seek(SeekFrom::Start(b_range.start))?;
    let (mut x, mut y) = (vec![0; BLOCK], vec![0; BLOCK]);
    let mut left = len;
    while left > 0 {
        let n = left.min(BLOCK as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        left -= n as u64;
        let done = (len - left) as f64 / len as f64;
        progress.store(500 + (done * 500.0) as u32, Ordering::Relaxed);
    }
    Ok(true)
}

/// The original's permissions, dates, and on macOS its Finder tags and
/// other extended attributes, onto the copy that replaces it.
fn keep_attributes(original: &Path, copy: &Path) -> Result<(), String> {
    let failed = |e: io::Error| format!("cannot carry over the file's dates and attributes: {e}");
    let meta = fs::metadata(original).map_err(failed)?;
    #[cfg(target_os = "macos")]
    copy_extended_attributes(original, copy).map_err(failed)?;
    fs::set_permissions(copy, meta.permissions()).map_err(failed)?;
    let mut times = FileTimes::new().set_modified(meta.modified().map_err(failed)?);
    if let Ok(accessed) = meta.accessed() {
        times = times.set_accessed(accessed);
    }
    #[cfg(target_os = "macos")]
    if let Ok(created) = meta.created() {
        use std::os::macos::fs::FileTimesExt;
        times = times.set_created(created);
    }
    #[cfg(windows)]
    if let Ok(created) = meta.created() {
        use std::os::windows::fs::FileTimesExt;
        times = times.set_created(created);
    }
    OpenOptions::new()
        .write(true)
        .open(copy)
        .and_then(|f| {
            f.set_times(times)?;
            // On the disk before it takes the original's place, or a power
            // cut soon after could leave neither.
            f.sync_all()
        })
        .map_err(failed)
}

#[cfg(target_os = "macos")]
fn copy_extended_attributes(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn copyfile(
            from: *const c_char,
            to: *const c_char,
            state: *mut c_void,
            flags: u32,
        ) -> c_int;
    }
    const COPYFILE_ACL: u32 = 1 << 0;
    const COPYFILE_XATTR: u32 = 1 << 2;
    let path = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (from, to) = (path(from)?, path(to)?);
    // SAFETY: both paths are NUL-terminated and outlive the call; copyfile
    // accepts a null state.
    let status = unsafe {
        copyfile(
            from.as_ptr(),
            to.as_ptr(),
            std::ptr::null_mut(),
            COPYFILE_ACL | COPYFILE_XATTR,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Renames `path` to `name` in the same folder, never over another file.
pub fn rename(path: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    let reserved: &[char] = if cfg!(windows) {
        &['/', '\\', ':', '<', '>', '"', '|', '?', '*']
    } else {
        &['/', '\\', ':']
    };
    if name.is_empty()
        || name.starts_with('.')
        || name.contains(reserved)
        || name.chars().any(char::is_control)
    {
        return Err(format!(
            "\"{name}\" cannot be a file name: it must not start with a dot or hold any of {}",
            reserved.iter().collect::<String>()
        ));
    }
    let target = path.with_file_name(name);
    if target == path {
        return Ok(target);
    }
    // A change of case only, on a disk that ignores case, finds the file
    // itself under the new name.
    if target.exists() && !same_file(path, &target) {
        return Err(format!("{name} already exists in this folder"));
    }
    fs::rename(path, &target).map_err(|e| format!("cannot rename: {e}"))?;
    Ok(target)
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{self, tests::temp_file};
    use crate::tags::Field;
    use crate::wav::tests::{build, marker};
    use std::io::Cursor;

    /// A copy, named `copy`, of the file `name` in testdata, for a test to
    /// change.
    fn fixture(name: &str, copy: &str) -> PathBuf {
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name);
        temp_file(copy, &fs::read(from).unwrap())
    }

    fn edits_of(path: &Path) -> Edits {
        audio::open(path).unwrap().edits.unwrap()
    }

    fn fields(block: &Block) -> Vec<(&str, &str)> {
        block
            .fields
            .iter()
            .map(|f| (f.key.as_str(), f.value.as_str()))
            .collect()
    }

    fn added(key: &str, value: &str) -> Field {
        Field {
            key: key.into(),
            value: value.into(),
            from: None,
        }
    }

    #[test]
    fn tags_change_in_every_kind_of_file_lofty_writes_and_the_audio_stays_as_it_was() {
        for (name, key) in [
            ("tagged.mp3", "TXXX:Species"),
            ("tagged.aiff", "TXXX:Species"),
            ("tagged.flac", "SPECIES"),
            ("tagged.m4a", "----:com.apple.iTunes:Species"),
            ("tagged.ogg", "SPECIES"),
        ] {
            let path = fixture(name, name);
            let original = fixture(name, &format!("original-{name}"));
            let saved = edits_of(&path);
            let mut edits = saved.clone();
            let block = &mut edits.tags[0];
            block
                .fields
                .iter_mut()
                .find(|f| f.value == "Pier")
                .unwrap()
                .value = "New pier".into();
            block.fields.retain(|f| f.value != "Diane");
            block.fields.push(added(key, "Myotis daubentonii"));
            save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
            let back = edits_of(&path);
            let now = fields(&back.tags[0]);
            assert!(
                now.contains(&(key, "Myotis daubentonii")),
                "{name}: {now:?}"
            );
            assert!(now.iter().any(|f| f.1 == "New pier"), "{name}: {now:?}");
            assert!(
                !now.iter().any(|f| f.1 == "Diane" || f.1 == "Pier"),
                "{name}: {now:?}"
            );
            assert_eq!(back.tags[0].version, saved.tags[0].version, "{name}");
            assert_eq!(
                back.tags[1..],
                saved.tags[1..],
                "{name}: the other tags stay"
            );
            assert!(same_packets(&original, &path).unwrap(), "{name}");
            assert!(!temp_path(&path).exists());
            fs::remove_file(&path).unwrap();
            fs::remove_file(&original).unwrap();
        }
    }

    #[test]
    fn any_one_field_of_any_tag_changes_or_goes_on_its_own() {
        use lofty::ape::{ApeItem, ApeTag};
        use lofty::config::WriteOptions;
        use lofty::tag::{ItemValue, TagExt};
        // An APE tag beside the other two, and enough fields in each tag
        // for one to have others on both sides.
        let filled = |name: &str| {
            let path = fixture(name, &format!("one-{name}"));
            if name == "tagged.mp3" {
                let mut ape = ApeTag::new();
                for key in ["Title", "Artist", "Comment"] {
                    let value = ItemValue::Text("windy".into());
                    ape.insert(ApeItem::new(key.into(), value).unwrap());
                }
                ape.save_to_path(&path, WriteOptions::default()).unwrap();
            }
            let saved = edits_of(&path);
            let mut edits = saved.clone();
            for block in &mut edits.tags {
                match block.kind {
                    Kind::Mp4 => block
                        .fields
                        .extend([added("©cmt", "windy"), added("©day", "2026")]),
                    Kind::Id3v2 => block.fields.push(added("TDRC", "2026-05-31")),
                    _ => {}
                }
            }
            if edits != saved {
                save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
            }
            path
        };
        for name in [
            "tagged.mp3",
            "tagged.aiff",
            "tagged.flac",
            "tagged.m4a",
            "tagged.ogg",
        ] {
            let shape = edits_of(&filled(name)).tags;
            for (i, block) in shape.iter().enumerate() {
                for j in 0..block.fields.len() {
                    for out in [false, true] {
                        // An ID3v1 tag always has all its fields.
                        if out && block.kind == Kind::Id3v1 {
                            continue;
                        }
                        let path = filled(name);
                        let saved = edits_of(&path);
                        let mut edits = saved.clone();
                        let fields = &mut edits.tags[i].fields;
                        if out {
                            fields.remove(j);
                        } else {
                            fields[j].value = "2025".into();
                            if fields[j].key == "Track" {
                                fields[j].value = "7".into();
                            }
                        }
                        let want = edits.tags[i].clone();
                        let changes = edits.changes(&saved).unwrap();
                        let done = save(&path, &changes, &AtomicU32::new(0));
                        assert_eq!(done, Ok(()), "{name} {} {j} {out}", block.title());
                        let back = edits_of(&path).tags;
                        assert!(tags::matches(back.get(i), &want), "{name}: {back:?}");
                        fs::remove_file(&path).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn an_ogg_grows_by_what_a_tag_does_and_no_more() {
        let path = fixture("tagged.ogg", "grows.ogg");
        let size = || fs::metadata(&path).unwrap().len();
        let before = size();
        let saved = edits_of(&path);
        let mut edits = saved.clone();
        edits.tags[0].fields[0].value.push_str("0123456789");
        save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
        assert_eq!(size(), before + 10);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_track_number_stays_as_it_was_written_when_another_field_changes() {
        for name in ["tagged.flac", "tagged.ogg"] {
            let path = fixture(name, &format!("track-{name}"));
            let saved = edits_of(&path);
            let mut edits = saved.clone();
            let numbers = [added("TRACKNUMBER", "03/12"), added("DISCNUMBER", "01")];
            edits.tags[0].fields.extend(numbers);
            save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
            let saved = edits_of(&path);
            let mut edits = saved.clone();
            edits.tags[0].fields[0].value = "New pier".into();
            save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
            let back = edits_of(&path);
            let now = fields(&back.tags[0]);
            assert!(now.contains(&("TRACKNUMBER", "03/12")), "{name}: {now:?}");
            assert!(now.contains(&("DISCNUMBER", "01")), "{name}: {now:?}");
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn a_date_id3v2_cannot_keep_is_refused_with_the_ways_it_can() {
        let path = fixture("tagged.mp3", "date.mp3");
        let saved = edits_of(&path);
        let mut edits = saved.clone();
        edits.tags[0].fields.push(added("TDRC", "31 May 2026"));
        let why = save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap_err();
        assert!(why.contains("2026-05-31"), "{why}");
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_flac_keeps_its_pictures_when_a_tag_changes() {
        use lofty::file::AudioFile;
        use lofty::flac::FlacFile;
        use lofty::ogg::OggPictureStorage;
        use lofty::picture::{MimeType, Picture, PictureInformation, PictureType};
        let read = |path: &Path| {
            FlacFile::read_from(&mut File::open(path).unwrap(), Default::default()).unwrap()
        };
        let path = fixture("tagged.flac", "pictures.flac");
        let mut file = read(&path);
        for (kind, size) in [(PictureType::CoverFront, 5000), (PictureType::Other, 70)] {
            let picture = Picture::unchecked(vec![7; size])
                .pic_type(kind)
                .mime_type(MimeType::Png)
                .build();
            file.insert_picture(picture, Some(PictureInformation::default()))
                .unwrap();
        }
        file.save_to_path(&path, Default::default()).unwrap();
        let pictures = read(&path).pictures().to_vec();
        assert_eq!(pictures.len(), 2);
        let saved = edits_of(&path);
        assert_eq!(saved.tags[0].other.len(), 2, "{:?}", saved.tags[0].other);
        let mut edits = saved.clone();
        edits.tags[0].fields[0].value = "New pier".into();
        save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
        assert_eq!(read(&path).pictures(), pictures);
        assert_eq!(edits_of(&path).tags[0].fields[0].value, "New pier");
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_flac_s_other_blocks_and_audio_stay_as_they_were_with_padding_or_without() {
        // The blocks of a FLAC file, and what comes after them.
        let split = |file: &[u8]| {
            let (mut blocks, mut at) = (Vec::new(), 4);
            loop {
                let size = u32::from_be_bytes([0, file[at + 1], file[at + 2], file[at + 3]]);
                let end = at + 4 + size as usize;
                blocks.push((file[at] & 0x7F, file[at + 4..end].to_vec()));
                if file[at] & 0x80 != 0 {
                    return (blocks, file[end..].to_vec());
                }
                at = end;
            }
        };
        let path = fixture("tagged.flac", "blocks.flac");
        let (own, audio) = split(&fs::read(&path).unwrap());
        let others = [(2, b"testdata".to_vec()), (3, vec![0; 18])];
        for padding in [0, 40, 4096] {
            let mut file = b"fLaC".to_vec();
            let mut blocks = vec![own[0].clone(), others[0].clone(), own[1].clone()];
            blocks.extend([(1, vec![0; padding]), others[1].clone()]);
            for (i, (kind, body)) in blocks.iter().enumerate() {
                file.push(kind | u8::from(i + 1 == blocks.len()) << 7);
                file.extend(&(body.len() as u32).to_be_bytes()[1..]);
                file.extend(body);
            }
            let head = file.len();
            file.extend(&audio);
            for more in [1, 30, 45, 200] {
                fs::write(&path, &file).unwrap();
                let saved = edits_of(&path);
                let mut edits = saved.clone();
                edits.tags[0].fields[0].value.push_str(&"x".repeat(more));
                save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
                let now = fs::read(&path).unwrap();
                let (after, sound) = split(&now);
                assert!(sound == audio, "{padding} {more}");
                let kinds: Vec<u8> = after.iter().map(|b| b.0).filter(|k| *k != 1).collect();
                assert_eq!(kinds, [0, 2, 4, 3]);
                assert!(after.contains(&own[0]) && others.iter().all(|b| after.contains(b)));
                let left = (padding + 4).checked_sub(more);
                let stays = left.is_some_and(|left| left == 0 || left >= 4);
                assert_eq!(now.len() - sound.len() == head, stays, "{padding} {more}");
                assert_eq!(edits_of(&path).tags[0].fields[0].value.len(), 4 + more);
            }
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn tags_something_else_changed_since_opening_stop_the_save_and_the_file_stays() {
        let path = fixture("tagged.mp3", "stale.mp3");
        let saved = edits_of(&path);
        let mut theirs = saved.clone();
        theirs.tags[0].fields[0].value = "theirs".into();
        save(&path, &theirs.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
        let before = fs::read(&path).unwrap();
        let mut mine = saved.clone();
        mine.tags[0].fields[0].value = "mine".into();
        let why = save(&path, &mine.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap_err();
        assert!(why.contains("changed since"), "{why}");
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn chunks_something_else_changed_since_opening_stop_the_save_too() {
        let path = temp_file("stale.wav", &build(false, &[], &samples()));
        let opened = edits_of(&path);
        let save_as = |change: &dyn Fn(&mut Edits)| {
            let mut edits = opened.clone();
            change(&mut edits);
            save(&path, &edits.changes(&opened).unwrap(), &AtomicU32::new(0))
        };
        save_as(&|theirs| {
            theirs.markers.push(marker(1, 100, 0, "theirs"));
            theirs.tags[0].fields.push(added("Note", "theirs"));
        })
        .unwrap();
        let before = fs::read(&path).unwrap();
        let mine: [&dyn Fn(&mut Edits); 3] = [
            &|mine| mine.markers.push(marker(1, 200, 0, "mine")),
            &|mine| mine.bext[0] = "mine".into(),
            &|mine| mine.tags[0].fields.push(added("Note", "mine")),
        ];
        for change in mine {
            let why = save_as(change).unwrap_err();
            assert!(why.contains("changed since"), "{why}");
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn guano_in_a_wav_changes_gains_fields_and_leaves_the_audio_alone() {
        let text = b"GUANO|Version: 1.0\nMake: Pettersson\n".to_vec();
        let file = build(false, &[(b"guan", text)], &samples());
        let path = temp_file("guano.wav", &file);
        let saved = edits_of(&path);
        let mut edits = saved.clone();
        let guano = edits
            .tags
            .iter_mut()
            .find(|b| b.kind == Kind::Guano)
            .unwrap();
        guano.fields[0].value = "Wildlife Acoustics".into();
        guano
            .fields
            .push(added("Species Manual ID", "Myotis daubentonii"));
        let saved_file = {
            save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
            fs::read(&path).unwrap()
        };
        let w = wav::parse(&mut Cursor::new(&saved_file)).unwrap();
        let o = wav::parse(&mut Cursor::new(&file)).unwrap();
        assert_eq!(
            w.guano.as_deref(),
            Some(
                "GUANO|Version: 1.0\nMake: Wildlife Acoustics\nSpecies Manual ID: Myotis daubentonii"
            )
        );
        let audio = |f: &[u8], w: &Wav| f[w.data.start as usize..w.data.end as usize].to_vec();
        assert_eq!(audio(&saved_file, &w), audio(&file, &o));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_wav_without_guano_gets_its_chunk_once_a_field_goes_in() {
        let path = temp_file("new-guano.wav", &build(false, &[], &samples()));
        let saved = edits_of(&path);
        let mut edits = saved.clone();
        let guano = edits
            .tags
            .iter_mut()
            .find(|b| b.kind == Kind::Guano)
            .unwrap();
        guano.fields.push(added("Loc Position", "-14.3 -67.7"));
        save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
        let w = wav::parse(&mut File::open(&path).unwrap()).unwrap();
        assert_eq!(
            w.guano.as_deref(),
            Some("GUANO|Version: 1.0\nLoc Position: -14.3 -67.7")
        );
        assert_eq!(w.chunks.last().map(|c| c.id), Some(*b"guan"));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn an_id3_tag_in_a_wav_changes_in_the_chunk_it_was_in() {
        use lofty::config::WriteOptions;
        use lofty::id3::v2::{Frame, FrameId, Id3v2Tag, TextInformationFrame};
        use lofty::tag::TagExt;
        let path = temp_file("id3.wav", &build(false, &[], &samples()));
        let mut tag = Id3v2Tag::default();
        let title = FrameId::new("TIT2").unwrap();
        tag.insert(Frame::Text(TextInformationFrame::new(
            title,
            lofty::TextEncoding::UTF8,
            "Pier",
        )));
        tag.save_to_path(&path, WriteOptions::default()).unwrap();
        let before = wav::parse(&mut File::open(&path).unwrap()).unwrap();
        let id3 = before.chunks.iter().find(|c| is_id3(&c.id)).unwrap().id;
        let saved = edits_of(&path);
        let mut edits = saved.clone();
        let block = edits
            .tags
            .iter_mut()
            .find(|b| b.kind == Kind::Id3v2)
            .unwrap();
        block.fields[0].value = "New pier".into();
        save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0)).unwrap();
        let back = tags::wav_id3(&path).unwrap().unwrap();
        assert_eq!(fields(&back), [("TIT2", "New pier")]);
        let after = wav::parse(&mut File::open(&path).unwrap()).unwrap();
        let ids = |w: &Wav| w.chunks.iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(&after), ids(&before));
        assert!(after.chunks.iter().any(|c| c.id == id3));
        fs::remove_file(&path).unwrap();
    }

    fn samples() -> Vec<i16> {
        (0..999).map(|i| (i * 37 % 2000) as i16 - 1000).collect()
    }

    fn ids(file: &[u8]) -> Vec<[u8; 4]> {
        let w = wav::parse(&mut Cursor::new(file)).unwrap();
        w.chunks.iter().map(|c| c.id).collect()
    }

    fn run(file: &[u8], changes: &Changes, name: &str) -> Vec<u8> {
        let path = temp_file(name, file);
        save(&path, changes, &AtomicU32::new(0)).unwrap();
        let saved = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(!temp_path(&path).exists());
        saved
    }

    #[test]
    fn saving_nothing_writes_the_same_file() {
        let file = build(
            false,
            &[(b"zoom", vec![1, 2, 3]), (b"JUNK", vec![0; 28])],
            &samples(),
        );
        assert_eq!(run(&file, &Changes::default(), "same.wav"), file);
    }

    #[test]
    fn changes_land_and_everything_else_stays_as_it_was() {
        let mut bext = vec![0u8; 602];
        bext[..3].copy_from_slice(b"old");
        let (cue, adtl) =
            wav::mark_bodies(&[marker(1, 100, 0, "start")], &wav::StoredMarks::default());
        let file = build(
            false,
            &[
                (b"bext", bext.clone()),
                (b"zoom", vec![9; 5]),
                (b"cue ", cue),
                (b"LIST", adtl.unwrap()),
            ],
            &samples(),
        );
        bext[..3].copy_from_slice(b"new");
        let changes = Changes {
            bext: Some(bext.clone()),
            info: Some(vec![(*b"INAM", "Loobu".into())]),
            markers: Some(vec![marker(1, 100, 0, "start"), marker(2, 400, 50, "owl")]),
            ixml: Some("<BWFXML><NOTE>n</NOTE></BWFXML>".into()),
            ..Changes::default()
        };
        let saved = run(&file, &changes, "changes.wav");
        let w = wav::parse(&mut Cursor::new(&saved)).unwrap();
        let o = wav::parse(&mut Cursor::new(&file)).unwrap();
        assert_eq!(w.bext.as_ref().unwrap().raw, bext);
        assert_eq!(w.info, [(*b"INAM", "Loobu".to_owned())]);
        assert_eq!(w.cues.as_deref(), changes.markers.as_deref());
        assert_eq!(w.ixml.as_deref(), Some("<BWFXML><NOTE>n</NOTE></BWFXML>"));
        let audio = |f: &[u8], w: &Wav| f[w.data.start as usize..w.data.end as usize].to_vec();
        assert_eq!(audio(&saved, &w), audio(&file, &o));
        assert_eq!(
            ids(&saved),
            [
                *b"fmt ", *b"bext", *b"zoom", *b"cue ", *b"LIST", *b"data", *b"LIST", *b"iXML"
            ]
        );
        let zoom = |f: &[u8]| {
            let w = wav::parse(&mut Cursor::new(f)).unwrap();
            let z = w
                .chunks
                .iter()
                .find(|c| &c.id == b"zoom")
                .unwrap()
                .body
                .clone();
            f[z.start as usize..z.end as usize].to_vec()
        };
        assert_eq!(zoom(&saved), zoom(&file));
    }

    #[test]
    fn a_save_that_leaves_the_audio_in_place_gives_the_file_a_copy_would() {
        let bext = vec![b'a'; 602];
        let info = |text: &str| wav::info_body(&[(*b"ICMT", text.into())], &[]);
        for rf64 in [false, true] {
            // An odd number of bytes of audio, and chunks on both sides.
            let mut file = build(rf64, &[(b"bext", bext.clone())], &samples());
            let end = file.len();
            file.truncate(end - 1);
            let size = (samples().len() * 2 - 1) as u64;
            if rf64 {
                file[28..36].copy_from_slice(&size.to_le_bytes());
            } else {
                file[end - size as usize - 5..][..4].copy_from_slice(&(size as u32).to_le_bytes());
            }
            file.push(0);
            for (id, body) in [
                (b"LIST", info("a comment that goes")),
                (b"zoom", vec![9; 6]),
            ] {
                file.extend(id);
                file.extend((body.len() as u32).to_le_bytes());
                file.extend(&body);
                file.extend(vec![0; body.len() % 2]);
            }
            for changes in [
                Changes {
                    markers: Some(vec![marker(1, 100, 0, "owl")]),
                    ..Changes::default()
                },
                Changes {
                    bext: Some(vec![b'b'; 602]),
                    info: Some(Vec::new()),
                    ..Changes::default()
                },
                Changes {
                    bext: Some(vec![b'b'; 700]),
                    ..Changes::default()
                },
            ] {
                let path = temp_file("place.wav", &file);
                let temp = temp_path(&path);
                let mut original = File::open(&path).unwrap();
                let w = wav::parse(&mut original).unwrap();
                let tags = TagChunks::new(&path, &w, &changes).unwrap();
                let mut written = |shared: bool| {
                    let _ = fs::remove_file(&temp);
                    let shared = shared && clone(&path, &temp);
                    let progress = AtomicU32::new(0);
                    let copied =
                        write(&mut original, &w, &changes, &tags, &temp, shared, &progress)
                            .unwrap();
                    verify(&mut original, &w, &changes, &tags, &temp, copied, &progress).unwrap();
                    (copied, fs::read(&temp).unwrap())
                };
                let (whole, in_place) = (written(false), written(true));
                assert!(whole.0 && whole.1 == in_place.1);
                let moves = changes.bext.as_ref().is_some_and(|b| b.len() != 602);
                if cfg!(target_os = "macos") {
                    assert_eq!(in_place.0, moves);
                }
                fs::remove_file(&temp).unwrap();
                fs::remove_file(&path).unwrap();
            }
        }
    }

    #[test]
    fn a_new_header_goes_before_the_audio_and_new_marks_after_it() {
        let file = build(false, &[], &samples());
        let changes = Changes {
            bext: Some(vec![0; 602]),
            markers: Some(vec![marker(1, 5, 0, "")]),
            ..Changes::default()
        };
        let saved = run(&file, &changes, "new.wav");
        assert_eq!(ids(&saved), [*b"fmt ", *b"bext", *b"data", *b"cue "]);
        let none = Changes {
            markers: Some(Vec::new()),
            ..Changes::default()
        };
        let cleared = run(&saved, &none, "cleared.wav");
        let w = wav::parse(&mut Cursor::new(&cleared)).unwrap();
        assert_eq!(w.cues, Some(Vec::new()));
    }

    #[test]
    fn a_second_header_stays_and_every_info_list_goes_into_one() {
        let info = |id: &[u8; 4], value: &str| wav::info_body(&[(*id, value.into())], &[]);
        let header = |text: &[u8]| {
            let mut bext = vec![0u8; 602];
            bext[..text.len()].copy_from_slice(text);
            bext
        };
        let file = build(
            false,
            &[
                (b"bext", header(b"first")),
                (b"LIST", info(b"INAM", "a")),
                (b"bext", header(b"second")),
                (b"LIST", info(b"ICMT", "b")),
            ],
            &samples(),
        );
        let changes = Changes {
            bext: Some(header(b"edited")),
            info: Some(vec![(*b"INAM", "a".into()), (*b"ICMT", "c".into())]),
            ..Changes::default()
        };
        let saved = run(&file, &changes, "twice.wav");
        assert_eq!(
            ids(&saved),
            [*b"fmt ", *b"bext", *b"LIST", *b"bext", *b"data"]
        );
        let w = wav::parse(&mut Cursor::new(&saved)).unwrap();
        assert_eq!(w.bext.unwrap().raw, header(b"edited"));
        assert_eq!(
            w.info,
            [(*b"INAM", "a".to_owned()), (*b"ICMT", "c".to_owned())]
        );
        let second = &w.chunks[3].body;
        assert_eq!(
            saved[second.start as usize..second.end as usize],
            header(b"second")
        );
    }

    #[test]
    fn rf64_stays_rf64_with_its_sizes_in_ds64() {
        let file = build(true, &[], &samples());
        let changes = Changes {
            info: Some(vec![(*b"ICMT", "big".into())]),
            ..Changes::default()
        };
        let saved = run(&file, &changes, "wide.wav");
        let w = wav::parse(&mut Cursor::new(&saved)).unwrap();
        assert_eq!((w.container, w.frames()), ("RF64", 999));
        let size = u64::from_le_bytes(saved[20..28].try_into().unwrap());
        assert_eq!(size, saved.len() as u64 - 8);
    }

    #[test]
    fn a_file_something_else_writes_to_is_left_alone() {
        use std::sync::atomic::AtomicBool;
        let path = temp_file("recording.wav", &build(false, &[], &vec![5; 4_000_000]));
        assert!(settled(&path).unwrap_err().contains("moments ago"));
        let mut recorder = OpenOptions::new().append(true).open(&path).unwrap();
        let (started, done) = (AtomicBool::new(false), AtomicBool::new(false));
        let changes = Changes {
            info: Some(vec![(*b"ICMT", "x".into())]),
            ..Changes::default()
        };
        let (result, wrote) = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    recorder.write_all(&[1; 64]).unwrap();
                    started.store(true, Ordering::Relaxed);
                }
                recorder.metadata().unwrap().len()
            });
            while !started.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
            let result = save(&path, &changes, &AtomicU32::new(0));
            done.store(true, Ordering::Relaxed);
            (result, writer.join().unwrap())
        });
        assert!(result.unwrap_err().contains("changed while"));
        assert_eq!(fs::metadata(&path).unwrap().len(), wrote);
        let then = SystemTime::now() - 2 * SETTLED;
        recorder.set_modified(then).unwrap();
        assert_eq!(settled(&path), Ok(()));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn dates_are_kept() {
        let path = temp_file("dates.wav", &build(false, &[], &samples()));
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(then)
            .unwrap();
        let changes = Changes {
            info: Some(vec![(*b"ICMT", "x".into())]),
            ..Changes::default()
        };
        save(&path, &changes, &AtomicU32::new(0)).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(modified, then);
    }

    #[cfg(unix)]
    #[test]
    fn a_save_through_a_link_changes_the_file_it_points_at() {
        let path = temp_file("linked.wav", &build(false, &[], &samples()));
        let link = path.with_extension("link.wav");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let info = [(*b"ICMT", "x".to_owned())];
        let changes = Changes {
            info: Some(info.to_vec()),
            ..Changes::default()
        };
        save(&link, &changes, &AtomicU32::new(0)).unwrap();
        assert!(link.is_symlink());
        fs::remove_file(&link).unwrap();
        let w = wav::parse(&mut File::open(&path).unwrap()).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(w.info, info);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_locked_file_is_refused_and_leaves_no_copy_behind() {
        let path = fixture("tagged.flac", "locked.flac");
        let flag = |flag: &str| {
            let run = std::process::Command::new("chflags")
                .arg(flag)
                .arg(&path)
                .status();
            assert!(run.unwrap().success());
        };
        let saved = edits_of(&path);
        let mut edits = saved.clone();
        edits.tags[0].fields[0].value = "New pier".into();
        flag("uchg");
        let result = save(&path, &edits.changes(&saved).unwrap(), &AtomicU32::new(0));
        flag("nouchg");
        fs::remove_file(&path).unwrap();
        assert!(result.unwrap_err().contains("locked"));
        assert!(!temp_path(&path).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_save_that_cannot_finish_leaves_the_original_as_it_was() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("soundcheck-locked-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("locked.wav");
        let file = build(false, &[], &samples());
        fs::write(&path, &file).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let changes = Changes {
            info: Some(vec![(*b"ICMT", "x".into())]),
            ..Changes::default()
        };
        let result = save(&path, &changes, &AtomicU32::new(0));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let after = fs::read(&path).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
        assert_eq!(after, file);
    }

    #[test]
    fn rename_never_replaces_another_file() {
        let a = temp_file("rename-a.wav", b"a");
        let b = temp_file("rename-b.wav", b"b");
        let b_name = b.file_name().unwrap().to_string_lossy().into_owned();
        assert!(rename(&a, &b_name).unwrap_err().contains("already exists"));
        assert_eq!(
            (fs::read(&a).unwrap(), fs::read(&b).unwrap()),
            (b"a".to_vec(), b"b".to_vec())
        );
        for bad in ["", "  ", "a/b.wav", ".hidden.wav"] {
            assert!(rename(&a, bad).is_err(), "{bad:?}");
        }
        let a_name = a.file_name().unwrap().to_string_lossy().into_owned();
        let moved = rename(&a, &a_name.replace("rename-a", "rename-c")).unwrap();
        assert!(!a.exists() && moved.exists());
        let upper = rename(&moved, &a_name.replace("rename-a", "RENAME-C")).unwrap();
        assert_eq!(fs::read(&upper).unwrap(), b"a");
        fs::remove_file(&upper).unwrap();
        fs::remove_file(&b).unwrap();
    }
}
