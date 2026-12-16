//! The URL file (`queue.jsonl`): every URL the crawl queues goes to disk once, so a waiting one
//! costs the frontier 16 bytes of memory instead of several hundred, and a crawl can be carried
//! on from the file. It only ever grows, one JSON line at a time: an entry when a URL is queued,
//! and that entry's place in the file, a bare number, once the URL has been dealt with.

use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use crate::frontier::UrlEntry;

/// Bytes gathered before a write.
const BUFFER: usize = 1 << 16;

/// Where an entry is in the file. Older entries have a lower `at`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub at: u64,
    pub len: u32,
}

// -----------------------------------------------------------------------------

/// After an I/O error, which `check` returns, nothing is read or written any more.
pub struct Journal {
    path: PathBuf,
    /// Locked for as long as it's open, so two crawls can't share an output directory. Every
    /// write goes to the end, wherever the last read was.
    file: File,
    /// The end of the file, not written yet.
    buf: Vec<u8>,
    written: u64,
    error: Option<io::Error>,
}

// -----------------------------------------------------------------------------

impl Journal {
    /// Fails if the file already exists.
    pub fn create(path: &Path) -> io::Result<Self> {
        Self::open(path, true)
    }

    // -------------------------------------------------------------------------

    fn open(path: &Path, new: bool) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        let file = options
            .read(true)
            .append(true)
            .create_new(new)
            .open(path)
            .map_err(|e| named(path, e))?;
        // Any other error means a file system without locks, which is no reason not to crawl.
        if let Err(TryLockError::WouldBlock) = file.try_lock() {
            let what = format!("{} is in use by another crawl", path.display());
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, what));
        }
        Ok(Self {
            path: path.to_owned(),
            file,
            buf: Vec::with_capacity(BUFFER),
            written: 0,
            error: None,
        })
    }

    // -------------------------------------------------------------------------

    /// Opens the file of an earlier crawl, cut back to its first `len` bytes, and goes through
    /// them in order: `queued` gets every entry, `done` the place of each one dealt with.
    pub fn resume(
        path: &Path,
        len: u64,
        mut queued: impl FnMut(Place, UrlEntry),
        mut done: impl FnMut(u64),
    ) -> io::Result<Self> {
        let mut journal = Self::open(path, false)?;
        let broken = |at: u64, why: &str| {
            let what = format!("{}: {why} at byte {at}", path.display());
            io::Error::new(io::ErrorKind::InvalidData, what)
        };
        let mut lines = BufReader::with_capacity(BUFFER, &journal.file).take(len);
        let (mut at, mut line) = (0, Vec::new());
        while at < len {
            line.clear();
            lines
                .read_until(b'\n', &mut line)
                .map_err(|e| named(path, e))?;
            if line.pop() != Some(b'\n') {
                return Err(broken(at, "it is cut off"));
            }
            let bad = |e: serde_json::Error| broken(at, &e.to_string());
            if line.first() == Some(&b'{') {
                let len = line.len() as u32;
                queued(
                    Place { at, len },
                    serde_json::from_slice(&line).map_err(bad)?,
                );
            } else {
                done(serde_json::from_slice(&line).map_err(bad)?);
            }
            at += line.len() as u64 + 1;
        }
        // Not through the append-only handle, which some systems don't let change the length.
        let cut = OpenOptions::new().write(true).open(path);
        cut.and_then(|f| f.set_len(len))
            .map_err(|e| named(path, e))?;
        journal.written = len;
        Ok(journal)
    }

    // -------------------------------------------------------------------------

    pub fn queued(&mut self, entry: &UrlEntry) -> Place {
        let start = self.buf.len();
        serde_json::to_writer(&mut self.buf, entry).expect("a URL entry is always valid JSON");
        let place = Place {
            at: self.written + start as u64,
            len: (self.buf.len() - start) as u32,
        };
        self.end_line();
        place
    }

    // -------------------------------------------------------------------------

    /// The entry at `at` won't be needed again, not even by a resumed crawl.
    pub fn done(&mut self, at: u64) {
        write!(self.buf, "{at}").expect("writing to memory can't fail");
        self.end_line();
    }

    // -------------------------------------------------------------------------

    fn end_line(&mut self) {
        self.buf.push(b'\n');
        if self.buf.len() >= BUFFER {
            self.flush();
        }
    }

    // -------------------------------------------------------------------------

    /// `None` after an error, this one included.
    pub fn read(&mut self, place: Place) -> Option<UrlEntry> {
        if self.error.is_some() {
            return None;
        }
        let len = place.len as usize;
        let entry = if let Some(start) = place.at.checked_sub(self.written) {
            serde_json::from_slice(&self.buf[start as usize..][..len]).map_err(io::Error::from)
        } else {
            let mut line = vec![0; len];
            let read = self.file.seek(SeekFrom::Start(place.at));
            read.and_then(|_| self.file.read_exact(&mut line))
                .and_then(|()| Ok(serde_json::from_slice(&line)?))
        };
        entry.map_err(|e| self.fail(e)).ok()
    }

    // -------------------------------------------------------------------------

    fn flush(&mut self) {
        if self.error.is_none()
            && let Err(e) = self.file.write_all(&self.buf)
        {
            self.fail(e);
        }
        self.written += self.buf.len() as u64;
        self.buf.clear();
    }

    // -------------------------------------------------------------------------

    fn fail(&mut self, e: io::Error) {
        self.error = Some(named(&self.path, e));
    }

    // -------------------------------------------------------------------------

    /// The error that stopped it, if there was one.
    pub fn check(&self) -> io::Result<()> {
        match &self.error {
            Some(e) => Err(io::Error::new(e.kind(), e.to_string())),
            None => Ok(()),
        }
    }

    // -------------------------------------------------------------------------

    /// Writes out what is buffered and returns the file's length, for `resume`, and a handle to
    /// sync it to disk with.
    pub fn save(&mut self) -> io::Result<(u64, File)> {
        self.flush();
        self.check()?;
        Ok((self.written, self.file.try_clone()?))
    }
}

// -----------------------------------------------------------------------------

/// I/O errors don't say which file they were about.
pub(crate) fn named(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}
