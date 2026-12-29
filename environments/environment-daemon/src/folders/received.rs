//! Contents on their way into a folder.
//!
//! Small ones share a file, where they are only appended, so a message with
//! thousands of them costs one write. One that comes in parts has a file of
//! its own, and the parts come in any order. A content is dropped as soon as it
//! is in the folder, and a shared file once none of its contents is needed. The
//! next ones arrive meanwhile, so there is another file after some megabytes.
//!
//! If too much waits, what was not used for the longest time makes room, and
//! nothing is ever refused: a sync would not get any further, and the next one
//! neither. Whoever misses a content then sends it again.
//!
//! When a sync finishes, they are dropped. Only those whose change was not made
//! stay for a while, because the next sync tries again: a large file that
//! another program holds would otherwise be sent every time.
//!
//! Nothing here waits for the disk: whoever takes a content out checks its
//! digest, and one that a loss of power damaged is asked for again.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
};

use environment_protocol::{
    data::folder::ContentPart,
    error::{PreconditionReason, ProtocolError},
    paths::ContentDigest,
};
use sha2::{Digest as _, Sha256};

use super::{
    index::{Index, Stored},
    storage_error,
};
use crate::filesystem::io_error;

const SHARED_PREFIX: &str = "shared-";
/// A shared file that has this size gets nothing more.
const SEGMENT_BYTES: u64 = 32 * 1024 * 1024;
/// Contents that were received and not used yet. One is always taken, also if it
/// is larger.
const MAX_WAITING_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Contents that are only partly here, of one folder. The oldest goes first.
const MAX_PARTIAL: usize = 64;
const BUFFER_BYTES: usize = 256 * 1024;
/// What stays after a sync, of one folder.
const MAX_KEPT: usize = 1_000;
const MAX_KEPT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_KEPT_MS: u64 = 24 * 60 * 60 * 1000;

pub(super) struct Received {
    directory: PathBuf,
    /// Contents of which some parts are here.
    partial: HashMap<ContentDigest, Partial>,
    /// Counts parts.
    clock: u64,
    /// Shared files and their sizes. The last one is written to.
    segments: BTreeMap<u64, u64>,
    next_segment: u64,
    /// Smaller in tests.
    pub most_bytes: u64,
    pub segment_bytes: u64,
}

struct Partial {
    /// Of the beginning that is here without a gap, and its length.
    hash: Sha256,
    hashed: u64,
    /// Parts after a gap: where each begins and ends.
    later: BTreeMap<u64, u64>,
    size: u64,
    /// When the last part came, by the count of all parts.
    touched: u64,
}

impl Partial {
    /// The size of its file. Not every system stores a gap without its bytes.
    fn bytes(&self) -> u64 {
        let later = self.later.last_key_value();
        later.map_or(self.hashed, |(_, to)| *to)
    }

    /// Notes a part that was written to `file`, and hashes what has no gap
    /// before it any more.
    fn add(&mut self, from: u64, data: &[u8], file: &mut File) -> io::Result<()> {
        let mut to = from + data.len() as u64;
        if from <= self.hashed {
            self.hash.update(&data[(self.hashed - from) as usize..]);
            self.hashed = to;
        } else {
            let mut from = from;
            // One with those it touches.
            while let Some((begins, ends)) = self.later.range(..=to).next_back() {
                let (begins, ends) = (*begins, *ends);
                if ends < from {
                    break;
                }
                self.later.remove(&begins);
                (from, to) = (from.min(begins), to.max(ends));
            }
            self.later.insert(from, to);
        }
        let mut buffer = Vec::new();
        while let Some(entry) = self.later.first_entry() {
            let (begins, ends) = (*entry.key(), *entry.get());
            if begins > self.hashed {
                break;
            }
            entry.remove();
            buffer.resize(BUFFER_BYTES, 0);
            file.seek(SeekFrom::Start(self.hashed))?;
            while self.hashed < ends {
                let length = (ends - self.hashed).min(BUFFER_BYTES as u64) as usize;
                file.read_exact(&mut buffer[..length])?;
                self.hash.update(&buffer[..length]);
                self.hashed += length as u64;
            }
        }
        Ok(())
    }
}

impl Received {
    /// Parts that an earlier daemon got are of no use: nobody knows the state
    /// of their hash any more.
    pub fn open(directory: PathBuf) -> io::Result<Self> {
        std::fs::create_dir_all(&directory)?;
        let mut segments = BTreeMap::new();
        for entry in std::fs::read_dir(&directory)?.flatten() {
            let segment = entry.file_name().to_str().and_then(|name| {
                let number = name.strip_prefix(SHARED_PREFIX)?;
                number.parse::<u64>().ok()
            });
            if entry.path().extension().is_some_and(|part| part == "part") {
                std::fs::remove_file(entry.path())?;
            } else if let Some(segment) = segment {
                segments.insert(segment, entry.metadata()?.len());
            }
        }
        Ok(Self {
            directory,
            partial: HashMap::new(),
            clock: 0,
            next_segment: segments.last_key_value().map_or(0, |(last, _)| last + 1),
            segments,
            most_bytes: MAX_WAITING_BYTES,
            segment_bytes: SEGMENT_BYTES,
        })
    }

    fn own_file(&self, digest: &ContentDigest) -> PathBuf {
        self.directory.join(digest.hex())
    }

    fn part_file(&self, digest: &ContentDigest) -> PathBuf {
        self.directory.join(format!("{}.part", digest.hex()))
    }

    fn segment_file(&self, segment: u64) -> PathBuf {
        self.directory.join(format!("{SHARED_PREFIX}{segment}"))
    }

    fn waiting_bytes(&self, index: &Index) -> rusqlite::Result<u64> {
        Ok(index.own_received_bytes()?
            + self.segments.values().sum::<u64>()
            + self.partial.values().map(Partial::bytes).sum::<u64>())
    }

    /// Drops others until the contents of `parts` fit, or nothing else is left.
    fn make_room(&mut self, index: &mut Index, parts: &[&ContentPart]) -> rusqlite::Result<()> {
        let mut sizes: HashMap<ContentDigest, u64> = HashMap::new();
        for part in parts {
            let end = part.offset.saturating_add(part.data.len() as u64);
            let size = sizes.entry(part.digest).or_default();
            *size = end.max(*size);
        }
        let coming: u64 = sizes
            .iter()
            .map(|(digest, size)| {
                let here = self.partial.get(digest).map_or(0, Partial::bytes);
                size.saturating_sub(here)
            })
            .sum();
        let waiting = self.waiting_bytes(index)?;
        let mut too_much = (waiting + coming).saturating_sub(self.most_bytes);
        if too_much == 0 {
            return Ok(());
        }
        // Those of an earlier sync, then beginnings, then the others.
        let mut own: Vec<_> = index
            .all_received()?
            .into_iter()
            .filter(|(_, stored)| stored.place.is_none())
            .collect();
        own.sort_by_key(|(_, stored)| (stored.kept_ms.is_none(), stored.kept_ms));
        let kept = own.partition_point(|(_, stored)| stored.kept_ms.is_some());
        let others = own.split_off(kept);
        self.drop_own(index, own, &mut too_much)?;
        let mut partial: Vec<_> = self
            .partial
            .iter()
            .filter(|(digest, _)| !sizes.contains_key(digest))
            .map(|(digest, partial)| (partial.touched, *digest, partial.bytes()))
            .collect();
        partial.sort_unstable_by_key(|(touched, ..)| *touched);
        for (_, digest, bytes) in partial {
            if too_much == 0 {
                return Ok(());
            }
            self.drop_partial(&digest);
            too_much = too_much.saturating_sub(bytes);
        }
        self.drop_own(index, others, &mut too_much)?;
        for (segment, bytes) in self.segments.clone() {
            if too_much == 0 {
                return Ok(());
            }
            index.write(|writer| writer.forget_segment(segment))?;
            self.drop_segment(segment);
            too_much = too_much.saturating_sub(bytes);
        }
        Ok(())
    }

    fn drop_own(
        &self,
        index: &mut Index,
        contents: Vec<(ContentDigest, Stored)>,
        too_much: &mut u64,
    ) -> rusqlite::Result<()> {
        for (digest, stored) in contents {
            if *too_much == 0 {
                break;
            }
            index.write(|writer| writer.forget_received(&digest))?;
            let _ = std::fs::remove_file(self.own_file(&digest));
            *too_much = too_much.saturating_sub(stored.size);
        }
        Ok(())
    }

    /// If its file stays, it is tried again later.
    fn drop_segment(&mut self, segment: u64) {
        match std::fs::remove_file(self.segment_file(segment)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {}
            _ => drop(self.segments.remove(&segment)),
        }
    }

    /// Appends to a shared file. Answers which one, and where the data begins.
    fn append(&mut self, data: &[u8]) -> io::Result<(u64, u64)> {
        let last = self.segments.last_key_value();
        let segment = match last {
            Some((segment, size)) if *size < self.segment_bytes => *segment,
            _ => {
                self.next_segment += 1;
                self.next_segment - 1
            }
        };
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.segment_file(segment))?;
        let begins = file.seek(SeekFrom::End(0))?;
        self.segments.insert(segment, begins + data.len() as u64);
        file.write_all(data)?;
        Ok((segment, begins))
    }

    /// Takes parts of contents.
    pub fn write(&mut self, index: &mut Index, parts: &[ContentPart]) -> Result<(), ProtocolError> {
        let mut new = Vec::with_capacity(parts.len());
        for part in parts {
            let received = index.received(&part.digest).map_err(storage_error)?;
            if received.is_none() {
                new.push(part);
            }
        }
        self.make_room(index, &new).map_err(storage_error)?;
        let mut complete = Vec::new();
        let mut shared = Vec::new();
        for part in new {
            if part.offset == 0 && part.data.len() as u64 == part.size_bytes {
                let actual =
                    ContentDigest::from_sha256(Sha256::digest(part.data.as_slice()).into());
                if actual != part.digest {
                    return Err(mismatch(&part.digest, &actual));
                }
                self.drop_partial(&part.digest);
                complete.push((part.digest, part.size_bytes, Some(shared.len() as u64)));
                shared.extend_from_slice(part.data.as_slice());
            } else if self.write_part(part)? {
                complete.push((part.digest, part.size_bytes, None));
            }
        }
        let mut segment = (0, 0);
        if !shared.is_empty() {
            segment = self
                .append(&shared)
                .map_err(|error| io_error(error, "received content"))?;
        }
        let (segment, begins) = segment;
        index
            .write(|writer| {
                for (digest, size, position) in &complete {
                    let place = position.map(|position| (segment, begins + position));
                    writer.received(
                        digest,
                        Stored {
                            size: *size,
                            place,
                            kept_ms: None,
                        },
                    )?;
                }
                Ok(())
            })
            .map_err(storage_error)
    }

    /// True once the content is complete.
    fn write_part(&mut self, part: &ContentPart) -> Result<bool, ProtocolError> {
        let digest = &part.digest;
        let path = self.part_file(digest);
        let io = |error| io_error(error, digest);
        let data = part.data.as_slice();
        let end = part.offset.saturating_add(data.len() as u64);
        if end > part.size_bytes {
            return Err(ProtocolError::invalid_field(
                "parts",
                format!("{digest} has more bytes than its sizeBytes"),
            ));
        }
        self.clock += 1;
        let is_new = !self.partial.contains_key(digest);
        if is_new && self.partial.len() >= MAX_PARTIAL {
            let oldest = self
                .partial
                .iter()
                .min_by_key(|(_, partial)| partial.touched);
            let oldest = *oldest.expect("there are some").0;
            self.drop_partial(&oldest);
        }
        let partial = self.partial.entry(*digest).or_insert_with(|| Partial {
            hash: Sha256::new(),
            hashed: 0,
            later: BTreeMap::new(),
            size: part.size_bytes,
            touched: 0,
        });
        if partial.size != part.size_bytes {
            return Err(ProtocolError::invalid_field(
                "parts",
                format!("{digest} had {} bytes before", partial.size),
            ));
        }
        partial.touched = self.clock;
        if end <= partial.hashed {
            return Ok(false);
        }
        // Opened for each part: many contents can be under way.
        let written = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(is_new)
            .open(&path)
            .and_then(|mut file| {
                file.seek(SeekFrom::Start(part.offset))?;
                file.write_all(data)?;
                partial.add(part.offset, data, &mut file)
            });
        if let Err(error) = written {
            // How much of it was written is unknown.
            self.drop_partial(digest);
            return Err(io(error));
        }
        if partial.hashed < partial.size {
            return Ok(false);
        }
        let actual = ContentDigest::from_sha256(partial.hash.clone().finalize().into());
        if actual != *digest {
            self.drop_partial(digest);
            return Err(mismatch(digest, &actual));
        }
        self.partial.remove(digest);
        std::fs::rename(&path, self.own_file(digest)).map_err(io)?;
        Ok(true)
    }

    fn drop_partial(&mut self, digest: &ContentDigest) {
        if self.partial.remove(digest).is_some() {
            let _ = std::fs::remove_file(self.part_file(digest));
        }
    }

    /// How much of a content is here without a gap, if it is not complete.
    pub fn progress(&self, digest: &ContentDigest) -> Option<u64> {
        let hashed = self.partial.get(digest)?.hashed;
        (hashed > 0).then_some(hashed)
    }

    /// Drops contents that are in the folder now. The room they take is needed
    /// for the next ones: a sync can bring more than fits here.
    pub fn drop_used(&mut self, index: &mut Index, used: &[ContentDigest]) -> rusqlite::Result<()> {
        if used.is_empty() {
            return Ok(());
        }
        index.write(|writer| {
            used.iter()
                .try_for_each(|digest| writer.forget_received(digest))
        })?;
        for digest in used {
            // One of a shared file has none of its own.
            let _ = std::fs::remove_file(self.own_file(digest));
        }
        let needed = index.needed_segments()?;
        let unused = self.segments.keys().filter(|one| !needed.contains(one));
        for segment in unused.copied().collect::<Vec<_>>() {
            self.drop_segment(segment);
        }
        Ok(())
    }

    /// Takes over a file that is about to lose its content.
    pub fn keep(
        &mut self,
        index: &mut Index,
        digest: &ContentDigest,
        mut file: File,
    ) -> Result<(), ProtocolError> {
        if index.received(digest).map_err(storage_error)?.is_some() {
            return Ok(());
        }
        let io = |error| io_error(error, digest);
        let part = self.part_file(digest);
        let mut copy = File::create(&part).map_err(io)?;
        let size = io::copy(&mut file, &mut copy).map_err(io)?;
        drop(copy);
        std::fs::rename(&part, self.own_file(digest)).map_err(io)?;
        index
            .write(|writer| {
                writer.received(
                    digest,
                    Stored {
                        size,
                        place: None,
                        kept_ms: None,
                    },
                )
            })
            .map_err(storage_error)
    }

    /// Where the content is, if it was received.
    pub fn find(
        &self,
        index: &Index,
        digest: &ContentDigest,
    ) -> Result<Option<ReceivedContent>, ProtocolError> {
        let stored = index.received(digest).map_err(storage_error)?;
        Ok(stored.map(|stored| ReceivedContent {
            file: match stored.place {
                Some((segment, _)) => self.segment_file(segment),
                None => self.own_file(digest),
            },
            position: stored.place.map_or(0, |(_, position)| position),
            size: stored.size,
        }))
    }

    /// Contents that stay when a sync finishes, each in a file of its own by
    /// now: those in `unused`, and those that stayed before. None that is in
    /// the folder, and none for too long.
    pub fn keep_unused(
        &self,
        index: &Index,
        unused: &HashSet<ContentDigest>,
        held: &HashSet<String>,
        now_ms: u64,
    ) -> rusqlite::Result<Vec<(ContentDigest, Stored)>> {
        let mut kept: Vec<_> = index
            .all_received()?
            .into_iter()
            .filter(|(digest, stored)| match stored.kept_ms {
                Some(since) => now_ms.saturating_sub(since) < MAX_KEPT_MS,
                None => unused.contains(digest),
            })
            .collect();
        if kept.is_empty() {
            return Ok(kept);
        }
        let mut here = HashSet::new();
        index.each_seen(|path, content| {
            if !held.contains(path) {
                here.extend(content.digest());
            }
        })?;
        // The largest are the ones worth it.
        kept.sort_by_key(|(_, stored)| Reverse(stored.size));
        let mut bytes = 0;
        let mut count = 0;
        kept.retain_mut(|(digest, stored)| {
            let fits = count < MAX_KEPT && bytes + stored.size <= MAX_KEPT_BYTES;
            if here.contains(digest) || !fits || self.own(digest, stored).is_err() {
                return false;
            }
            stored.kept_ms.get_or_insert(now_ms);
            bytes += stored.size;
            count += 1;
            true
        });
        Ok(kept)
    }

    /// Gives a content of a shared file one of its own.
    fn own(&self, digest: &ContentDigest, stored: &mut Stored) -> io::Result<()> {
        let Some((segment, position)) = stored.place else {
            return Ok(());
        };
        let content = ReceivedContent {
            file: self.segment_file(segment),
            position,
            size: stored.size,
        };
        let part = self.part_file(digest);
        io::copy(&mut content.open()?, &mut File::create(&part)?)?;
        std::fs::rename(&part, self.own_file(digest))?;
        stored.place = None;
        Ok(())
    }

    /// Drops everything but `kept`, after the index did.
    pub fn clear(&mut self, kept: &[(ContentDigest, Stored)]) {
        let kept: HashSet<PathBuf> = kept
            .iter()
            .map(|(digest, _)| self.own_file(digest))
            .collect();
        self.partial.clear();
        self.segments.clear();
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            return;
        };
        for entry in entries.flatten() {
            if kept.contains(&entry.path()) {
                continue;
            }
            if let Err(error) = std::fs::remove_file(entry.path()) {
                eprintln!(
                    "lightspeed-envd: could not remove {}: {error}",
                    entry.path().display()
                );
            }
        }
    }
}

/// The place of one content.
pub(super) struct ReceivedContent {
    file: PathBuf,
    position: u64,
    size: u64,
}

/// A file with contents that stays open, because many are read from it.
pub(super) struct OpenedContent {
    path: PathBuf,
    file: File,
}

impl ReceivedContent {
    /// Reads from the file in `last` if it is the right one.
    pub fn open_again<'a>(
        &self,
        last: &'a mut Option<OpenedContent>,
    ) -> io::Result<io::Take<&'a File>> {
        let opened = match last.take() {
            Some(opened) if opened.path == self.file => opened,
            _ => OpenedContent {
                path: self.file.clone(),
                file: File::open(&self.file)?,
            },
        };
        let mut file = &last.insert(opened).file;
        file.seek(SeekFrom::Start(self.position))?;
        Ok(file.take(self.size))
    }

    pub fn open(&self) -> io::Result<Box<dyn Read>> {
        let mut file = File::open(&self.file)?;
        file.seek(SeekFrom::Start(self.position))?;
        Ok(Box::new(file.take(self.size)))
    }
}

fn mismatch(digest: &ContentDigest, actual: &ContentDigest) -> ProtocolError {
    ProtocolError::failed_precondition(
        PreconditionReason::DigestMismatch,
        format!("the content of {digest} has the digest {actual}"),
    )
}
