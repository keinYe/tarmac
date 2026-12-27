//! Token usage from agents' own records (v3 `packages/daemon/src/usage.ts`). Records are
//! undocumented internal formats: parsing is defensive, and a failure leaves the session without
//! usage ("running") instead of guessing.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tarmac_proto::TokenUsage;

pub mod history;

/// Each poll reads at most this much, so a large first load catches up over later polls.
pub const POLL_BYTES: u64 = 4 * 1024 * 1024;
/// A longer line is skipped: tool output, images or compacted history, never a token count.
pub const LINE_BYTES: usize = 8 * 1024 * 1024;
const CHUNK_BYTES: u64 = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("record path must be absolute")]
    RelativePath,
    #[error("record is not a regular file")]
    NotRegularFile,
    /// The record contradicts the session or holds an invalid count; the reader stays failed
    /// until the file is replaced.
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A Kimi turn end read from its wire log (the supplementary end for a missing Stop hook).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEnd {
    pub reason: String,
    pub time: u64,
}

/// One reader owns one exact conversation in one observed process.
pub trait UsageReader: Send {
    /// Reads what was appended since the last poll; `Ok(None)` until the totals are known.
    fn poll(&mut self) -> Result<Option<TokenUsage>, UsageError>;

    /// The exact record selected by this reader, once its conversation is known.
    fn history_source(&self) -> Option<history::HistorySource> {
        None
    }

    /// A turn end the record reported for `turn` (Kimi only).
    fn turn_end(&self, _turn: u64) -> Option<TurnEnd> {
        None
    }

    /// Optional live model, reasoning effort and context window metadata from the record.
    fn session_meta(&self) -> crate::SessionMetadata {
        crate::SessionMetadata::default()
    }
}

/// A non-negative count that fits a JavaScript safe integer, as v3 required.
pub fn count(value: Option<&serde_json::Value>) -> Result<u64, UsageError> {
    const SAFE: u64 = (1 << 53) - 1;
    match value.and_then(serde_json::Value::as_u64) {
        Some(count) if count <= SAFE => Ok(count),
        _ => Err(UsageError::Invalid("token 计数无效".into())),
    }
}

/// Checked sum of counts (fails like v3 when a total leaves the safe range).
pub fn add(a: u64, b: u64) -> Result<u64, UsageError> {
    match a.checked_add(b) {
        Some(sum) if sum < (1 << 53) => Ok(sum),
        _ => Err(UsageError::Invalid("token 计数无效".into())),
    }
}

/// Incremental line reader over one append-only JSONL record (the IO half of v3 `UsageReader`):
/// keeps the offset and the incomplete last line, and starts over when the file is replaced
/// (another inode), truncated, or rewritten in place with the same size.
#[derive(Debug)]
pub struct JsonlTail {
    file: PathBuf,
    offset: u64,
    identity: Option<(u64, u64)>,
    modified: Option<SystemTime>,
    pending: Vec<u8>,
    /// Inside a line that already exceeded [`LINE_BYTES`].
    skipping: bool,
    anchors: Option<Anchors>,
}

#[derive(Debug, Default)]
struct Anchors {
    head: Vec<u8>,
    tail: Vec<u8>,
}

const ANCHOR_BYTES: usize = 4096;

impl Anchors {
    fn unchanged(&self, file: &mut File, offset: u64) -> io::Result<bool> {
        let mut bytes = [0; ANCHOR_BYTES];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut bytes[..self.head.len()])?;
        if bytes[..self.head.len()] != self.head {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(offset - self.tail.len() as u64))?;
        file.read_exact(&mut bytes[..self.tail.len()])?;
        Ok(bytes[..self.tail.len()] == self.tail)
    }

    fn append(&mut self, bytes: &[u8]) {
        let remaining = ANCHOR_BYTES - self.head.len();
        self.head
            .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        if bytes.len() >= ANCHOR_BYTES {
            self.tail.clear();
            self.tail
                .extend_from_slice(&bytes[bytes.len() - ANCHOR_BYTES..]);
        } else {
            let excess = (self.tail.len() + bytes.len()).saturating_sub(ANCHOR_BYTES);
            self.tail.drain(..excess);
            self.tail.extend_from_slice(bytes);
        }
    }
}

/// What [`JsonlTail::poll_positioned`] hands over, in file order.
enum Piece<'a> {
    /// A complete line without its newline.
    Line { start: u64, bytes: &'a [u8] },
    /// Part of a line longer than [`LINE_BYTES`], newline included. `end` is the offset after the
    /// line once it is complete.
    Skipped { bytes: &'a [u8], end: Option<u64> },
}

/// What one [`JsonlTail::poll`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Polled {
    /// The file was replaced or truncated: callers drop everything parsed so far before the lines
    /// of this poll arrive.
    pub restarted: bool,
    /// The whole file has been read.
    pub caught_up: bool,
}

impl JsonlTail {
    pub fn new(file: &Path) -> Result<Self, UsageError> {
        if !file.is_absolute() {
            return Err(UsageError::RelativePath);
        }
        Ok(Self {
            file: file.to_owned(),
            offset: 0,
            identity: None,
            modified: None,
            pending: Vec::new(),
            skipping: false,
            anchors: None,
        })
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    fn track_append_anchors(&mut self) {
        self.anchors = Some(Anchors::default());
    }

    /// Reads appended bytes (at most [`POLL_BYTES`]) and hands each complete line to `line`.
    /// `restart` runs first when the file was replaced. Lines longer than [`LINE_BYTES`] are
    /// skipped.
    pub fn poll(
        &mut self,
        mut restart: impl FnMut(),
        mut line: impl FnMut(&[u8]),
    ) -> Result<Polled, UsageError> {
        self.poll_positioned(
            |restarted, _| {
                if restarted {
                    restart();
                }
            },
            |piece| {
                if let Piece::Line { bytes, .. } = piece {
                    line(bytes);
                }
            },
        )
    }

    fn poll_positioned(
        &mut self,
        mut opened: impl FnMut(bool, u64),
        mut piece: impl FnMut(Piece),
    ) -> Result<Polled, UsageError> {
        let mut file = File::open(&self.file)?;
        let info = file.metadata()?;
        if !info.is_file() {
            return Err(UsageError::NotRegularFile);
        }
        let identity = file_identity(&info);
        let modified = info.modified().ok();
        let size = info.len();
        let restarted = identity != self.identity
            || size < self.offset
            || (size == self.offset && modified != self.modified)
            || (self.offset > 0
                && size > self.offset
                && !self.anchors.as_ref().map_or(Ok(true), |anchors| {
                    anchors.unchanged(&mut file, self.offset)
                })?);
        if restarted {
            self.offset = 0;
            self.pending.clear();
            self.skipping = false;
            if let Some(anchors) = &mut self.anchors {
                *anchors = Anchors::default();
            }
        }
        opened(restarted, size);
        self.identity = identity;
        self.modified = modified;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut budget = POLL_BYTES;
        let mut buffer = vec![0; CHUNK_BYTES as usize];
        while self.offset < size && budget > 0 {
            let want = CHUNK_BYTES.min(size - self.offset).min(budget) as usize;
            let read = file.read(&mut buffer[..want])?;
            if read == 0 {
                break;
            }
            let line_start = self.offset - self.pending.len() as u64;
            self.offset += read as u64;
            budget -= read as u64;
            if let Some(anchors) = &mut self.anchors {
                anchors.append(&buffer[..read]);
            }
            // What was already pending holds no newline.
            let mut searched = self.pending.len();
            self.pending.extend_from_slice(&buffer[..read]);
            let mut start = 0;
            while let Some(at) = self.pending[searched..].iter().position(|&b| b == b'\n') {
                let end = searched + at;
                piece(
                    if std::mem::take(&mut self.skipping) || end - start > LINE_BYTES {
                        Piece::Skipped {
                            bytes: &self.pending[start..=end],
                            end: Some(line_start + end as u64 + 1),
                        }
                    } else {
                        Piece::Line {
                            start: line_start + start as u64,
                            bytes: &self.pending[start..end],
                        }
                    },
                );
                start = end + 1;
                searched = start;
            }
            self.pending.drain(..start);
            if self.skipping || self.pending.len() > LINE_BYTES {
                self.skipping = true;
                piece(Piece::Skipped {
                    bytes: &self.pending,
                    end: None,
                });
                self.pending.clear();
            }
        }
        Ok(Polled {
            restarted,
            caught_up: self.offset == size,
        })
    }
}

/// Device and inode where the platform has them; `None` otherwise (Windows), in which case a
/// replaced file is detected by size and modification time only.
fn file_identity(info: &std::fs::Metadata) -> Option<(u64, u64)> {
    tarmac_sys::files::identity(info)
}

#[cfg(test)]
mod tests;
