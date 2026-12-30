//! The identity of an entry on disk, for telling "still the file this code
//! looked at" from "another file that has its name now".
//!
//! A path names whatever is there at the moment of each call, so two looks at
//! one path can see two files. The values here are read in one call each and
//! compared afterwards:
//!
//! - Unix: device and inode from `lstat`, with the modification time, the
//!   length and the change time.
//! - Windows: volume serial number and file index from
//!   `GetFileInformationByHandle`, with the last write time and the size, and
//!   the change time from `FileBasicInfo`. The handle is opened for metadata
//!   only, sharing everything, so it blocks no other program's write, rename
//!   or delete, and it does not follow a reparse point.
//! - Any other target has nothing to compare, and every look answers
//!   `ErrorKind::Unsupported`, so a caller that needs an identity refuses
//!   rather than guesses.
//!
//! A [`FileJudgment`] is the one look a replace takes before its body
//! streams. It keeps the handle it read the identity from, so the identity
//! cannot pass to another file while the replace waits to publish.

use std::ffi::OsStr;
use std::io;

use cap_std::fs::Dir;

/// Which entry a name holds: stable while the entry lives, whatever is
/// written to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeId {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume: u32,
    #[cfg(windows)]
    index: u64,
}

/// One regular file as a single look saw it: which file, and the marks that
/// move when it is written or changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileId {
    node: NodeId,
    len: u64,
    /// Modification time: seconds and nanoseconds on Unix, the `FILETIME`
    /// value on Windows.
    modified: (i64, i64),
    /// Change time, which a rename, a link and a mode change move as well
    /// as a write, and which no program can set back.
    changed: (i64, i64),
}

impl FileId {
    /// Whether `other` is the same file with the same length and
    /// modification time. The change time is left out, so this holds across
    /// a rename or a link of the file by the caller itself.
    pub(crate) fn same_file_unwritten(&self, other: &Self) -> bool {
        self.node == other.node && self.len == other.len && self.modified == other.modified
    }

    /// Whether `other` is the same file with the same length, modification
    /// time and change time, both change times readable. A write in place
    /// that keeps the length and puts the modification time back moves the
    /// change time, and so does a rename or a link of the file by anyone,
    /// the caller included. A change time that cannot be read never holds.
    pub(crate) fn same_file_unchanged(&self, other: &Self) -> bool {
        self.same_file_unwritten(other)
            && self.change_time_readable()
            && other.change_time_readable()
            && self.changed == other.changed
    }

    /// Whether the look read a change time. Zero is none: Windows answers a
    /// `ChangeTime` of zero where the file system keeps no change time (a
    /// failed query is an error, and no identity at all), and a Unix change
    /// time is stamped from the clock and cannot be set by a program, so no
    /// file carries zero as a real one either; the rule is the same on every
    /// target.
    fn change_time_readable(&self) -> bool {
        self.changed != (0, 0)
    }

    pub(crate) fn node(&self) -> NodeId {
        self.node
    }

    /// The file's length as the look read it.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Whether the file's modification time is earlier than `time`. A time
    /// the platform's look cannot place is never earlier.
    pub(crate) fn modified_before(&self, time: std::time::SystemTime) -> bool {
        self.modified_time().is_some_and(|modified| modified < time)
    }

    /// The modification time as a point in time, where the look gives one.
    fn modified_time(&self) -> Option<std::time::SystemTime> {
        use std::time::{Duration, UNIX_EPOCH};
        let since_epoch = self.modified_nanos()?;
        let nanos = Duration::from_nanos(u64::try_from(since_epoch.unsigned_abs()).ok()?);
        if since_epoch >= 0 {
            UNIX_EPOCH.checked_add(nanos)
        } else {
            UNIX_EPOCH.checked_sub(nanos)
        }
    }

    /// The modification time in nanoseconds from the Unix epoch.
    fn modified_nanos(&self) -> Option<i128> {
        #[cfg(unix)]
        {
            Some(i128::from(self.modified.0) * 1_000_000_000 + i128::from(self.modified.1))
        }
        // `FILETIME` counts 100 ns ticks from 1601-01-01, 11 644 473 600 s
        // before the Unix epoch.
        #[cfg(windows)]
        {
            Some((i128::from(self.modified.0) - 116_444_736_000_000_000) * 100)
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }
}

impl NodeId {
    /// Whether `other` lives on the same device (Unix) or volume (Windows)
    /// as this entry. Necessary for a rename between the two and not
    /// sufficient: two mounts of one filesystem share a device, and a rename
    /// from one to the other is still refused as crossing devices, which only
    /// a rename itself finds out.
    pub(crate) fn same_device(&self, other: &NodeId) -> bool {
        #[cfg(unix)]
        {
            self.dev == other.dev
        }
        #[cfg(windows)]
        {
            self.volume == other.volume
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = other;
            false
        }
    }
}

/// A [`NodeId`] as a record on disk keeps it: device and inode on Unix,
/// volume serial number and file index on Windows. It names an entry only
/// on the machine, and the filesystem, that wrote it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NodeStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume: u32,
    #[cfg(windows)]
    index: u64,
}

/// A [`FileId`] as a record on disk keeps it: the [`NodeStamp`] of the file,
/// its length, and its modification and change times as the pairs the look
/// read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileStamp {
    #[serde(flatten)]
    node: NodeStamp,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<NodeId> for NodeStamp {
    fn from(node: NodeId) -> Self {
        #[cfg(not(any(unix, windows)))]
        let _ = node;
        Self {
            #[cfg(unix)]
            dev: node.dev,
            #[cfg(unix)]
            ino: node.ino,
            #[cfg(windows)]
            volume: node.volume,
            #[cfg(windows)]
            index: node.index,
        }
    }
}

impl From<NodeStamp> for NodeId {
    fn from(stamp: NodeStamp) -> Self {
        #[cfg(not(any(unix, windows)))]
        let _ = stamp;
        Self {
            #[cfg(unix)]
            dev: stamp.dev,
            #[cfg(unix)]
            ino: stamp.ino,
            #[cfg(windows)]
            volume: stamp.volume,
            #[cfg(windows)]
            index: stamp.index,
        }
    }
}

impl From<FileId> for FileStamp {
    fn from(file: FileId) -> Self {
        Self {
            node: file.node.into(),
            len: file.len,
            modified: file.modified,
            changed: file.changed,
        }
    }
}

impl From<FileStamp> for FileId {
    fn from(stamp: FileStamp) -> Self {
        Self {
            node: stamp.node.into(),
            len: stamp.len,
            modified: stamp.modified,
            changed: stamp.changed,
        }
    }
}

#[cfg(unix)]
impl NodeId {
    pub(crate) fn from_metadata(meta: &cap_std::fs::Metadata) -> Self {
        use cap_std::fs::MetadataExt as _;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

#[cfg(unix)]
impl FileId {
    /// The identity `meta` describes, or `None` when it is not a regular
    /// file (a directory, a symlink read by `lstat`, a special file).
    pub(crate) fn from_metadata(meta: &cap_std::fs::Metadata) -> Option<Self> {
        use cap_std::fs::MetadataExt as _;
        if !meta.file_type().is_file() {
            return None;
        }
        Some(Self {
            node: NodeId::from_metadata(meta),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    /// [`from_metadata`](Self::from_metadata) for the `std` metadata of an
    /// open descriptor, the stat of the handle itself.
    fn from_std_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        if !meta.file_type().is_file() {
            return None;
        }
        Some(Self {
            node: NodeId {
                dev: meta.dev(),
                ino: meta.ino(),
            },
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// Which file a judgment found ([`FileJudgment::node`]): its device and
/// inode on Unix, its volume serial number and file index on Windows. It is
/// compared only for equality, and it names one file only while a handle of
/// that file is open, since the number of a freed file can be given to
/// another file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileNode(NodeId);

/// The whole number a volume gives an entry, a file or a directory, in one
/// of two shapes: a device and an inode, as Unix numbers an entry, or a
/// volume serial number and a 128-bit file id, as Windows does. A value of
/// either shape exists on every platform, since a record written on one
/// platform is read on any. Two numbers are equal only in the same shape with
/// every part equal, so the two shapes never match each other.
///
/// It is displayed as `<device>:<inode>`, both decimal, or as
/// `<serial>:<id>`, the serial decimal and the id as 32 lowercase hex
/// digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileNumber(Number);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Number {
    Unix { dev: u64, ino: u64 },
    Windows { serial: u64, id: [u8; 16] },
}

impl FileNumber {
    /// The inode or whole Windows id as written in a move record. This
    /// identifies an entry only in the domain of its workspace root.
    pub fn entry_id(self) -> String {
        self.stamp().id
    }

    /// The number of the entry with the inode `ino` on the device `dev`.
    pub(crate) fn unix(dev: u64, ino: u64) -> Self {
        Self(Number::Unix { dev, ino })
    }

    /// The number of the entry with the 128-bit file id `id`, its bytes in
    /// the sequence the volume gives them, on the volume with the serial
    /// number `serial`. Every number of this shape is built here.
    pub(crate) fn from_id_info(serial: u64, id: [u8; 16]) -> Self {
        Self(Number::Windows { serial, id })
    }

    /// The number of the entry the open handle `handle` is, read from the
    /// handle itself: the entry the handle holds whatever has its name now.
    /// Unix reads the handle's `fstat`; Windows its `FileIdInfo`, the whole
    /// 128-bit id.
    pub(crate) fn of_handle(handle: &impl Opened) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let stat = rustix::fs::fstat(handle)?;
            Ok(seen_number(Self::unix(
                widened(stat.st_dev),
                widened(stat.st_ino),
            )))
        }
        #[cfg(windows)]
        {
            Ok(seen_number(windows::number_of(handle)?))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = handle;
            Err(unsupported())
        }
    }

    /// The number and the kind of the entry `leaf` names in `parent` now,
    /// with no link followed: a link is itself the entry, of the kind
    /// [`EntryKind3::Other`]. `Ok(None)` is a name that holds nothing; any
    /// other failure of the look is the error. Unix looks at the name
    /// (`lstat`); Windows opens it for its metadata alone, sharing
    /// everything, the reparse point itself.
    pub(crate) fn at(parent: &Dir, leaf: &OsStr) -> io::Result<Option<(Self, EntryKind3)>> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            let meta = match parent.symlink_metadata(leaf) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            let kind = meta.file_type();
            Ok(Some((
                seen_number(Self::unix(meta.dev(), meta.ino())),
                EntryKind3::of(kind.is_dir(), kind.is_file()),
            )))
        }
        #[cfg(windows)]
        {
            let Some(file) = absent_as_none(windows::open(parent, leaf))? else {
                return Ok(None);
            };
            let (number, kind) = windows::numbered(&file)?;
            Ok(Some((seen_number(number), kind)))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (parent, leaf);
            Err(unsupported())
        }
    }

    /// [`at`](Self::at) for the last component of `path`, a path this
    /// process resolves from where it stands: the links before the last
    /// component are followed, a link at it is not.
    pub(crate) fn at_path(path: &std::path::Path) -> io::Result<Option<(Self, EntryKind3)>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = match std::fs::symlink_metadata(path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            let kind = meta.file_type();
            Ok(Some((
                seen_number(Self::unix(meta.dev(), meta.ino())),
                EntryKind3::of(kind.is_dir(), kind.is_file()),
            )))
        }
        #[cfg(windows)]
        {
            let Some(file) = absent_as_none(windows::open_path(path))? else {
                return Ok(None);
            };
            let (number, kind) = windows::numbered(&file)?;
            Ok(Some((seen_number(number), kind)))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err(unsupported())
        }
    }

    /// The number as a move record spells an entry's: the device and the
    /// inode in decimal for the Unix shape; no device, the volume being the
    /// record's own, and the id as 32 lowercase hex digits for the Windows
    /// shape.
    pub(crate) fn stamp(&self) -> crate::move_intent::Stamp {
        match self.0 {
            Number::Unix { dev, ino } => crate::move_intent::Stamp {
                dev: Some(dev),
                id: ino.to_string(),
            },
            Number::Windows { id, .. } => crate::move_intent::Stamp {
                dev: None,
                id: id.iter().map(|byte| format!("{byte:02x}")).collect(),
            },
        }
    }

    /// What says which volume the entry is on: the device of the Unix
    /// shape, the volume serial number of the Windows shape.
    pub(crate) fn device(&self) -> u64 {
        match self.0 {
            Number::Unix { dev, .. } => dev,
            Number::Windows { serial, .. } => serial,
        }
    }

    /// Test-only: this number with `delta` added to its device, where it is
    /// of the Unix shape; a number of the Windows shape is itself.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn shifted(self, delta: u64) -> Self {
        match self.0 {
            Number::Unix { dev, ino } => Self::unix(dev.wrapping_add(delta), ino),
            Number::Windows { .. } => self,
        }
    }
}

/// What kind of entry a name holds, as a look that reads its number tells
/// it ([`FileNumber::at`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind3 {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A link, a reparse point or a special file.
    Other,
}

#[cfg(any(unix, windows))]
impl EntryKind3 {
    fn of(directory: bool, file: bool) -> Self {
        if directory {
            Self::Directory
        } else if file {
            Self::File
        } else {
            Self::Other
        }
    }
}

/// A number a reader just read, as the test seam of a move answers it for
/// the scope open on this thread (`move_hooks`), and the number itself in a
/// build without the seam. Every reader of a live number ends here, so a
/// number fed or renumbered for a path is what each of them answers for it.
#[cfg(any(unix, windows))]
fn seen_number(read: FileNumber) -> FileNumber {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        crate::move_hooks::seen_number(read)
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    {
        read
    }
}

/// A device or an inode number of the platform's `stat`, whatever its width
/// and sign there, as `std` widens it for its metadata.
#[cfg(unix)]
fn widened(number: impl Into<i128>) -> u64 {
    number.into() as u64
}

/// An open of a name whose failure to find anything there is no error.
#[cfg(windows)]
fn absent_as_none(opened: io::Result<std::fs::File>) -> io::Result<Option<std::fs::File>> {
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl std::fmt::Display for FileNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Number::Unix { dev, ino } => write!(f, "{dev}:{ino}"),
            Number::Windows { serial, id } => {
                write!(f, "{serial}:")?;
                id.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
            }
        }
    }
}

/// A regular file as one open of its name saw it, held open.
///
/// A replace that streams its body before it publishes takes this first and
/// publishes only while the name still holds this file, unwritten: the same
/// device or volume and inode or file index, the same length and the same
/// modification time. A judgment made [`strict`](Self::strict) asks the
/// same change time as well. The handle the identity was read from is kept
/// for as long as the judgment lives, so the inode or file index cannot be
/// freed and given to another file in between; that is why a judgment is
/// neither `Clone` nor `Copy`, and why it should be dropped as soon as it
/// has been used.
///
/// - Unix: the name is opened once, without following a final symlink and
///   without blocking on a special file (`O_PATH` on Linux and Android,
///   `O_RDONLY | O_NONBLOCK` elsewhere), and the identity is that
///   descriptor's `fstat`. A file the process cannot open cannot be judged.
/// - Windows: the name is opened for metadata only, sharing everything and
///   without following a reparse point, so holding it blocks no other
///   program's write, rename or delete.
/// - Any other target cannot judge a file: time and length alone cannot
///   tell a file from a replacement of equal length and time.
#[derive(Debug)]
pub struct FileJudgment {
    id: FileId,
    /// Whether a later look must also find the judged change time.
    strict: bool,
    /// Whether the last look before a publication must also find, at the
    /// name, the whole number this judgment's own handle answers then.
    full: bool,
    _handle: std::fs::File,
}

impl FileJudgment {
    /// The judgment of the file `handle` holds, `id` being the identity a
    /// look read from that handle, of which `handle` may be a clone. No name
    /// is opened, so it judges the file that look saw whatever holds its
    /// name now, as [`reopen`] keeps the handle it read through.
    pub(crate) fn of_handle(handle: std::fs::File, id: FileId) -> Self {
        Self {
            id,
            strict: false,
            full: false,
            _handle: handle,
        }
    }

    /// The judgment of the file an observation read: `handle` is a clone of
    /// the handle the bytes were read through and `id` the identity taken
    /// from that handle before the first byte. It is strict
    /// ([`strict`](Self::strict)), and a publication it guards also compares
    /// whole numbers at its last look ([`held_number`](Self::held_number)):
    /// the name must hold the very entry this handle keeps, by the device
    /// and inode on Unix and by the volume serial number and all 128 bits of
    /// the file id on Windows, where the identity alone compares 64.
    pub(crate) fn of_read(handle: std::fs::File, id: FileId) -> Self {
        Self {
            id,
            strict: true,
            full: true,
            _handle: handle,
        }
    }

    /// This judgment, made strict: every look that compares it with the
    /// name (the judged look, the judged replace's last look) then also
    /// asks the change time the judgment read (the inode's change time on
    /// Unix, `ChangeTime` on Windows). A write in place that keeps the
    /// length and puts the modification time back moves the change time,
    /// so the file it leaves is not the judged file, and neither is the
    /// judged file renamed or linked since, by the caller or anyone else. A
    /// change time that cannot be read, on either side, is not the judged
    /// file. A judgment not made strict compares the file, its length and
    /// its modification time alone, so a caller's own rename of the file
    /// away and back still finds it.
    pub fn strict(self) -> Self {
        Self {
            strict: true,
            ..self
        }
    }

    /// The file's length when it was judged.
    pub fn size(&self) -> u64 {
        self.id.len
    }

    /// Which file was judged ([`FileNode`]), as the judgment's look read it.
    /// While the judgment lives its handle keeps that file, so its number is
    /// given to no other file: a judgment taken while this one lives that
    /// answers the same node judged the same file.
    pub fn node(&self) -> FileNode {
        FileNode(self.id.node)
    }

    /// Whether `current`, a later look at the name, is the judged file,
    /// unwritten: the same file, length and modification time
    /// ([`FileId::same_file_unwritten`]), and for a strict judgment the same
    /// readable change time too ([`FileId::same_file_unchanged`]).
    pub(crate) fn still_holds(&self, current: &FileId) -> bool {
        if self.strict {
            self.id.same_file_unchanged(current)
        } else {
            self.id.same_file_unwritten(current)
        }
    }

    /// The whole number of the judged file, read now from the judgment's
    /// own handle, for a judgment that compares whole numbers
    /// ([`of_read`](Self::of_read)); `None` for any other. While the handle
    /// is open its number is given to no other file, so a name that answers
    /// the same number holds the judged file.
    pub(crate) fn held_number(&self) -> Option<io::Result<FileNumber>> {
        self.full.then(|| FileNumber::of_handle(&self._handle))
    }

    pub(crate) fn matches_number(&self, number: FileNumber) -> bool {
        FileNumber::of_handle(&self._handle).is_ok_and(|held| held == number)
    }

    /// The judged file's metadata now, read from the judgment's own handle
    /// (`fstat`): the judged file whatever holds its name, read even where
    /// the file cannot be opened for reading.
    #[cfg(unix)]
    pub(crate) fn held_metadata(&self) -> io::Result<std::fs::Metadata> {
        self._handle.metadata()
    }

    /// Which file the judgment's own handle holds, read straight from that
    /// handle with nothing between (Unix: its `fstat`, device and inode;
    /// Windows: its file information, volume and file index), whatever the
    /// judgment's look read.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn held_node(&self) -> io::Result<NodeId> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = self._handle.metadata()?;
            Ok(NodeId {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            windows::raw_node_of(&self._handle)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(unsupported())
        }
    }

    /// The identity the judgment's look read, as it read it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn id(&self) -> FileId {
        self.id
    }
}

/// The file a staged commit wrote, held open by the one look the commit
/// took at the name after its publication ([`crate::Committed::Written`]):
/// a regular file with the device and inode, the length and the
/// modification time the write's temporary had after its last sync. The
/// look opened it for reading without following a link (Unix:
/// `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`; Windows: a read handle that shares
/// reading, writing and deleting and opens a reparse point itself), so the
/// handle reads that file whatever holds the name later.
///
/// Node, length and modification time cannot tell the written bytes from a
/// rewrite in place of equal length with its time put back, so only
/// [`holds`](Self::holds), which reads the bytes, says the file holds what
/// was written.
#[derive(Debug)]
pub struct WrittenFile {
    id: FileId,
    file: cap_std::fs::File,
}

impl WrittenFile {
    /// Keep `file`, the handle a look at a published name opened, `looked`
    /// being the identity read from it, where that is the file `written`
    /// names, unwritten: the same node, length and modification time. Any
    /// other file, or a look or a temporary with no identity, is `None`.
    pub(crate) fn of_look(
        file: cap_std::fs::File,
        looked: Option<FileId>,
        written: Option<FileId>,
    ) -> Option<Self> {
        let id = looked?;
        if !written?.same_file_unwritten(&id) {
            return None;
        }
        Some(Self { id, file })
    }

    /// Whether the file holds exactly `body`. It is read through the kept
    /// handle from its start, by reads that name their offset, at most one
    /// byte past `body`'s length: what it holds must have `body`'s length
    /// and SHA-256, and the handle's identity read after the read, its
    /// change time included, must still be the one the look read. So a
    /// rewrite in place since the look, its modification time put back or
    /// not, and one during this read are not taken for the written bytes.
    /// A read or a stat that fails answers false. A write in place that
    /// lands within the same tick of the file system's clock as the change
    /// before it moves no change time, so one that races this read inside
    /// that tick and leaves `body`'s bytes is not seen.
    pub fn holds(&self, body: &[u8]) -> bool {
        use sha2::{Digest, Sha256};
        const CHUNK: usize = 64 * 1024;
        let bound = body.len().saturating_add(1);
        let mut chunk = vec![0u8; bound.min(CHUNK)];
        let mut digest = Sha256::new();
        let mut read = 0;
        while read < bound {
            let want = (bound - read).min(chunk.len());
            let offset = u64::try_from(read).unwrap_or(u64::MAX);
            match crate::fs_ops::read_at(&self.file, &mut chunk[..want], offset) {
                Ok(0) => break,
                Ok(got) => {
                    digest.update(&chunk[..got]);
                    read += got;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        read == body.len()
            && digest.finalize() == Sha256::digest(body)
            && self
                .file
                .metadata()
                .and_then(|meta| file_of_open(&self.file, &meta))
                .is_ok_and(|now| now == Some(self.id))
    }
}

/// Open `leaf` in `parent` to read it, without following a final symlink
/// and without blocking on a FIFO put there since it was looked at. On
/// Windows open a reparse point itself so the identity read from the handle
/// can refuse it.
pub(crate) fn open_to_read(parent: &Dir, leaf: &OsStr) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags};
        let fd = openat(
            parent,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use cap_std::fs::OpenOptionsExt as _;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        Ok(parent.open_with(leaf, &options)?.into_std())
    }
}

/// What one read of a regular file through one handle found ([`record`]):
/// the identity read from that handle (node, length, modification time and
/// change time), and the length and SHA-256 of the raw bytes read through
/// it. It holds no handle.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ContentRecord {
    id: FileId,
    raw_len: u64,
    sha256: [u8; 32],
}

/// The answer of [`record`].
#[derive(Debug)]
pub(crate) enum Recorded {
    /// The file's record.
    Kept(ContentRecord),
    /// No record: no regular file at the name, a file over the limit, or an
    /// open, a look or a read that failed.
    Refused,
    /// The cancel callback answered yes before a chunk was read.
    Cancelled,
}

/// What a read through a handle found ([`read_digest`]).
enum Digested {
    /// How many bytes were read, and their SHA-256.
    Read { len: u64, sha256: [u8; 32] },
    /// The cancel callback answered yes before a chunk.
    Cancelled,
    /// A read failed.
    Failed,
}

/// Read at most `bound` bytes through `file`, a handle opened for this read
/// and so standing at the file's start, in chunks, `cancelled` asked before
/// each, and digest what was read (SHA-256).
fn read_digest(file: &std::fs::File, bound: u64, cancelled: &dyn Fn() -> bool) -> Digested {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    const CHUNK: usize = 64 * 1024;
    let size = |left: u64| usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
    let mut chunk = vec![0u8; size(bound)];
    let mut digest = Sha256::new();
    let mut reader = file;
    let mut read: u64 = 0;
    while read < bound {
        if cancelled() {
            return Digested::Cancelled;
        }
        let want = size(bound - read);
        match reader.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(got) => {
                digest.update(&chunk[..got]);
                read += got as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Digested::Failed,
        }
    }
    Digested::Read {
        len: read,
        sha256: digest.finalize().into(),
    }
}

/// Read the regular file `leaf` names in `parent` once, through one handle,
/// and record what it held ([`ContentRecord`]), the handle dropped before
/// the answer. The name is opened as [`open_to_read`] opens it and the
/// identity is read from that handle: anything but a regular file is
/// refused, and so is a file whose length is over `limit`, before any of
/// its bytes is read. Then at most `limit` + 1 bytes are read through the
/// handle and digested in chunks, `cancelled` asked before each, a yes
/// being [`Recorded::Cancelled`]; more than `limit` bytes are refused, and
/// so is any open, look or read that fails.
pub(crate) fn record(
    parent: &Dir,
    leaf: &OsStr,
    limit: u64,
    cancelled: &dyn Fn() -> bool,
) -> Recorded {
    let Ok(file) = open_to_read(parent, leaf) else {
        return Recorded::Refused;
    };
    let Ok(Some(id)) = file_of_handle(&file) else {
        return Recorded::Refused;
    };
    if id.len > limit {
        return Recorded::Refused;
    }
    match read_digest(&file, limit.saturating_add(1), cancelled) {
        Digested::Read { len, sha256 } if len <= limit => Recorded::Kept(ContentRecord {
            id,
            raw_len: len,
            sha256,
        }),
        Digested::Read { .. } | Digested::Failed => Recorded::Refused,
        Digested::Cancelled => Recorded::Cancelled,
    }
}

/// Open the name again as [`record`] opened it and keep that read handle as
/// a [`FileJudgment`] only where it is the file `record` describes, holding
/// what it held: the identity read from the handle equal to the record's in
/// all four fields (node, length, modification time and change time), and
/// at most the record's length + 1 bytes read through the handle, in chunks
/// with `cancelled` asked before each, being exactly that length with that
/// SHA-256. The four fields alone prove no continuity across the record's
/// dropped handle, since a file number can be given to another file and a
/// change time can be set, so the bytes are compared as well. A yes from
/// `cancelled`, any other file or other bytes, and any open, look or read
/// that fails are `None`.
pub(crate) fn reopen(
    parent: &Dir,
    leaf: &OsStr,
    record: &ContentRecord,
    cancelled: &dyn Fn() -> bool,
) -> Option<FileJudgment> {
    let file = open_to_read(parent, leaf).ok()?;
    let id = file_of_handle(&file).ok()??;
    if id != record.id {
        return None;
    }
    match read_digest(&file, record.raw_len.saturating_add(1), cancelled) {
        Digested::Read { len, sha256 } if len == record.raw_len && sha256 == record.sha256 => {
            Some(FileJudgment {
                id,
                strict: false,
                full: false,
                _handle: file,
            })
        }
        Digested::Read { .. } | Digested::Cancelled | Digested::Failed => None,
    }
}

/// Why the entry at a name is not a file a judgment can be made of.
#[derive(Debug)]
pub(crate) enum Unjudged {
    /// A directory.
    Directory,
    /// Anything else that is not a regular file, by the name
    /// [`crate::fs_ops::describe_file_kind`] gives its kind.
    Special(&'static str),
    /// The look failed: `ErrorKind::NotFound` is a name with no entry.
    Io(io::Error),
}

/// Judge the regular file `leaf` names in `parent` now ([`FileJudgment`]).
pub(crate) fn judge(parent: &Dir, leaf: &OsStr) -> Result<FileJudgment, Unjudged> {
    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags};

        // `O_PATH` opens no file, so it neither blocks nor needs a read
        // permission, and with `O_NOFOLLOW` it opens a final symlink itself,
        // which its stat then names. Elsewhere `O_NOFOLLOW` refuses a final
        // symlink and `O_NONBLOCK` keeps a FIFO with no writer from holding
        // the open.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = openat(parent, leaf, flags, Mode::empty()).map_err(|errno| {
            if names_a_symlink(errno) {
                Unjudged::Special("symlink")
            } else if errno == rustix::io::Errno::ISDIR {
                Unjudged::Directory
            } else {
                Unjudged::Io(errno.into())
            }
        })?;
        let handle = std::fs::File::from(fd);
        #[cfg(test)]
        judge_hooks::fire();
        let meta = handle.metadata().map_err(Unjudged::Io)?;
        let file_type = meta.file_type();
        if file_type.is_dir() {
            return Err(Unjudged::Directory);
        }
        match FileId::from_std_metadata(&meta).map(seen) {
            Some(id) => Ok(FileJudgment {
                id,
                strict: false,
                full: false,
                _handle: handle,
            }),
            None => Err(Unjudged::Special(crate::fs_ops::describe_file_kind(
                &file_type,
            ))),
        }
    }
    #[cfg(windows)]
    {
        let (handle, id) = windows::judge(parent, leaf)?;
        Ok(FileJudgment {
            id,
            strict: false,
            full: false,
            _handle: handle,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent, leaf);
        Err(Unjudged::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform cannot judge a file: it has no file identity to compare",
        )))
    }
}

/// Test-only: a closure the next [`judge`] on this thread runs between its
/// open of the name and its read of the identity, where another writer's
/// swap of the name is staged.
#[cfg(all(test, unix))]
pub(crate) mod judge_hooks {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static OPENED: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(crate) fn after_open(hook: impl FnOnce() + 'static) {
        OPENED.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn fire() {
        if let Some(hook) = OPENED.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

/// Test-only: the identity pins that are live, each registered under a
/// scope (a workspace's graph directory) by the node its own handle holds
/// ([`FileJudgment::held_node`]), so a count is answered by the files the
/// handles really hold. A pin registers when it is taken, and its
/// [`PinMark`] unregisters it on drop, with the handle it marks.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) mod pin_hooks {
    use super::NodeId;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    static PINS: LazyLock<Mutex<HashMap<PathBuf, Vec<NodeId>>>> = LazyLock::new(Default::default);

    /// One registered pin; dropping it unregisters the pin.
    #[derive(Debug)]
    pub(crate) struct PinMark {
        scope: PathBuf,
        node: NodeId,
    }

    impl Drop for PinMark {
        fn drop(&mut self) {
            let mut pins = PINS.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(nodes) = pins.get_mut(&self.scope) {
                if let Some(at) = nodes.iter().position(|node| *node == self.node) {
                    nodes.swap_remove(at);
                }
                if nodes.is_empty() {
                    pins.remove(&self.scope);
                }
            }
        }
    }

    /// Register a live pin of `node` under `scope`, until the mark drops.
    pub(crate) fn register(scope: &Path, node: NodeId) -> PinMark {
        PINS.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(scope.to_path_buf())
            .or_default()
            .push(node);
        PinMark {
            scope: scope.to_path_buf(),
            node,
        }
    }

    /// How many pins registered under `scope` are live.
    pub(crate) fn count(scope: &Path) -> usize {
        PINS.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(scope)
            .map_or(0, Vec::len)
    }

    /// Whether a live pin registered under any scope holds `node`.
    pub(crate) fn holds(node: NodeId) -> bool {
        PINS.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .any(|nodes| nodes.contains(&node))
    }
}

/// Test-only: a simulated reuse of a freed file number. While the guard
/// [`arm`](reuse_hooks::arm) returns lives, and while no live pin
/// ([`pin_hooks`]) holds the moved file's node, every identity look whose
/// node, as the platform read it, is the replacement file's answers the
/// moved file's node, its change time or both, as armed; the length and the
/// modification time stay the replacement's own, and a look at any other
/// file answers what it read. It is applied where each platform first reads
/// an identity ([`seen`], [`seen_node`]), never to the node a pin registers
/// ([`FileJudgment::held_node`]), so a pin of the replacement leaves it
/// armed. With nothing armed a look takes no lock.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) mod reuse_hooks {
    use super::{FileId, NodeId};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// One armed reuse, by its guard's key.
    #[derive(Clone, Copy)]
    struct Reuse {
        key: u64,
        moved: FileId,
        replacement: NodeId,
        node: bool,
        changed: bool,
    }

    static ARMED: AtomicUsize = AtomicUsize::new(0);
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static REUSES: LazyLock<Mutex<Vec<Reuse>>> = LazyLock::new(Default::default);

    /// One armed reuse; dropping it disarms the reuse.
    #[derive(Debug)]
    pub(crate) struct ReuseGuard(u64);

    impl Drop for ReuseGuard {
        fn drop(&mut self) {
            let mut reuses = REUSES.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(at) = reuses.iter().position(|reuse| reuse.key == self.0) {
                reuses.swap_remove(at);
                ARMED.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    /// Arm a reuse of `moved`'s file number by the file `replacement` was
    /// read of, until the guard drops: `node` answers `moved`'s node in
    /// place of the replacement's, `changed` its change time.
    pub(crate) fn arm(moved: FileId, replacement: FileId, node: bool, changed: bool) -> ReuseGuard {
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        REUSES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Reuse {
                key,
                moved,
                replacement: replacement.node,
                node,
                changed,
            });
        ARMED.fetch_add(1, Ordering::AcqRel);
        ReuseGuard(key)
    }

    /// The reuse armed for the file whose node a look read as `read`, while
    /// no live pin holds its moved file's node.
    fn active(read: NodeId) -> Option<Reuse> {
        if ARMED.load(Ordering::Acquire) == 0 {
            return None;
        }
        let reuse = REUSES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|reuse| reuse.replacement == read)
            .copied()?;
        (!super::pin_hooks::holds(reuse.moved.node)).then_some(reuse)
    }

    /// `id`, the identity a look read, as the reuse armed for its file
    /// answers it.
    pub(crate) fn file(id: FileId) -> FileId {
        let Some(reuse) = active(id.node) else {
            return id;
        };
        FileId {
            node: if reuse.node {
                reuse.moved.node
            } else {
                id.node
            },
            changed: if reuse.changed {
                reuse.moved.changed
            } else {
                id.changed
            },
            ..id
        }
    }

    /// `node`, the node a look read, as the reuse armed for its file
    /// answers it.
    pub(crate) fn node(node: NodeId) -> NodeId {
        match active(node) {
            Some(reuse) if reuse.node => reuse.moved.node,
            _ => node,
        }
    }
}

/// Test-only readings of an identity's marks.
#[cfg(any(test, feature = "test-hooks"))]
impl FileId {
    /// The modification time as the look read it: seconds and nanoseconds
    /// on Unix, the `FILETIME` value and 0 on Windows.
    pub(crate) fn modified_mark(&self) -> (i64, i64) {
        self.modified
    }

    /// The change time as the look read it, spelled as
    /// [`modified_mark`](Self::modified_mark) is.
    pub(crate) fn changed_mark(&self) -> (i64, i64) {
        self.changed
    }
}

/// The identity a look read, as the file-number reuse seam answers it in a
/// test build (`reuse_hooks`), and the identity itself in any other.
#[cfg(any(unix, windows))]
fn seen(id: FileId) -> FileId {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        reuse_hooks::file(id)
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    {
        id
    }
}

/// The node a look read, as [`seen`] answers an identity.
#[cfg(any(unix, windows))]
fn seen_node(node: NodeId) -> NodeId {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        reuse_hooks::node(node)
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    {
        node
    }
}

/// Whether an open with `O_NOFOLLOW` was refused because the name is a
/// symlink: `ELOOP` by POSIX, `EMLINK` on FreeBSD and `EFTYPE` on the other
/// BSDs.
#[cfg(unix)]
pub(crate) fn names_a_symlink(errno: rustix::io::Errno) -> bool {
    use rustix::io::Errno;
    #[cfg(any(
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd",
        target_vendor = "apple"
    ))]
    if errno == Errno::FTYPE {
        return true;
    }
    errno == Errno::LOOP || errno == Errno::MLINK
}

/// The regular file `leaf` names in `parent` now, without following a final
/// symlink. `Ok(None)` is an entry that is not a regular file; an absent name
/// is `ErrorKind::NotFound`.
pub(crate) fn file_at(parent: &Dir, leaf: &OsStr) -> io::Result<Option<FileId>> {
    #[cfg(unix)]
    {
        Ok(FileId::from_metadata(&parent.symlink_metadata(leaf)?).map(seen))
    }
    #[cfg(windows)]
    {
        windows::file_of(&windows::open(parent, leaf)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent, leaf);
        Err(unsupported())
    }
}

/// The regular file the open handle `file` is, with its marks, read from the
/// handle itself (`fstat` on Unix): the file the handle reads whatever holds
/// its name now. `Ok(None)` is a handle of anything else.
pub(crate) fn file_of_handle(file: &std::fs::File) -> io::Result<Option<FileId>> {
    #[cfg(unix)]
    {
        Ok(FileId::from_std_metadata(&file.metadata()?).map(seen))
    }
    #[cfg(windows)]
    {
        windows::file_of(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(unsupported())
    }
}

/// The regular file the open handle `file` is, with its marks, `meta` being
/// the handle's stat just read: on Unix that stat itself, so the identity
/// and the stat are one `fstat`; on Windows the handle's file information,
/// read now, which is no identity (`Ok(None)`) where its length or
/// modification time is not `meta`'s, since the file changed between the
/// two queries. `Ok(None)` is also a handle of anything else.
pub(crate) fn file_of_open(
    file: &cap_std::fs::File,
    meta: &cap_std::fs::Metadata,
) -> io::Result<Option<FileId>> {
    #[cfg(unix)]
    {
        let _ = file;
        Ok(FileId::from_metadata(meta).map(seen))
    }
    #[cfg(windows)]
    {
        let modified = meta.modified().ok().map(|time| time.into_std());
        Ok(windows::file_of(file)?
            .filter(|id| id.len == meta.len() && id.modified_time() == modified))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        Err(unsupported())
    }
}

/// Which entry the open handle `file` is, read from the handle itself.
pub(crate) fn node_of(file: &cap_std::fs::File) -> io::Result<NodeId> {
    #[cfg(unix)]
    {
        Ok(seen_node(NodeId::from_metadata(&file.metadata()?)))
    }
    #[cfg(windows)]
    {
        windows::node_of(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(unsupported())
    }
}

/// Which directory the open handle `dir` is, read from the handle itself.
pub(crate) fn dir_node(dir: &Dir) -> io::Result<NodeId> {
    #[cfg(unix)]
    {
        Ok(NodeId::from_metadata(&dir.dir_metadata()?))
    }
    #[cfg(windows)]
    {
        windows::node_of(dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        Err(unsupported())
    }
}

/// Open the directory `leaf` names in `parent`, without following a final
/// symlink and without blocking on a special file, and answer it only when
/// the handle is the directory `node`. `Ok(None)` is a name that no longer
/// holds that directory: nothing there, another directory, or anything
/// else.
pub(crate) fn open_dir_at(parent: &Dir, leaf: &OsStr, node: NodeId) -> io::Result<Option<Dir>> {
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        open_dir_with(
            parent,
            leaf,
            node,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
        )
    }
    #[cfg(windows)]
    {
        windows::open_dir(parent, leaf, node)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent, leaf, node);
        Err(unsupported())
    }
}

/// [`open_dir_at`] for a directory only passed through on the way to a name
/// inside it, with the same answers. On Linux, Android and FreeBSD, where
/// `cap_std`'s own directory open is an `O_PATH` one too, the handle is
/// opened with `O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, which asks
/// no permission of the directory itself, only the search of `parent` that
/// any open by name asks, so a directory this process may search but not
/// list (mode `0111`) opens. Such a handle is good for opening and looking
/// at names inside it, and for its own stat, which the check against `node`
/// reads. It cannot be listed or synced: `getdents` and `fsync` of an
/// `O_PATH` descriptor fail with `EBADF`, and the directory may grant no
/// read at all. Everywhere else this is [`open_dir_at`] itself.
pub(crate) fn pass_dir_at(parent: &Dir, leaf: &OsStr, node: NodeId) -> io::Result<Option<Dir>> {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        use rustix::fs::OFlags;
        open_dir_with(
            parent,
            leaf,
            node,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        open_dir_at(parent, leaf, node)
    }
}

/// Open `leaf` in `parent` with `flags`, which hold `O_DIRECTORY` and
/// `O_NOFOLLOW`, and answer the handle only when it is the directory
/// `node`. A symlink at the name is `Ok(None)`, refused with `ENOTDIR` by
/// `O_DIRECTORY` or with what [`names_a_symlink`] knows by `O_NOFOLLOW`.
#[cfg(unix)]
fn open_dir_with(
    parent: &Dir,
    leaf: &OsStr,
    node: NodeId,
    flags: rustix::fs::OFlags,
) -> io::Result<Option<Dir>> {
    use rustix::fs::{openat, Mode};
    use rustix::io::Errno;
    let dir = match openat(parent, leaf, flags, Mode::empty()) {
        Ok(fd) => Dir::from(fd),
        Err(errno) if errno == Errno::NOENT || errno == Errno::NOTDIR || names_a_symlink(errno) => {
            return Ok(None)
        }
        Err(errno) => return Err(errno.into()),
    };
    Ok((dir_node(&dir)? == node).then_some(dir))
}

/// The directory `leaf` names in `parent` now, without following a final
/// symlink. `Ok(None)` is an entry that is not a directory.
pub(crate) fn dir_at(parent: &Dir, leaf: &OsStr) -> io::Result<Option<NodeId>> {
    #[cfg(unix)]
    {
        let meta = parent.symlink_metadata(leaf)?;
        Ok(meta
            .file_type()
            .is_dir()
            .then(|| NodeId::from_metadata(&meta)))
    }
    #[cfg(windows)]
    {
        windows::dir_of(&windows::open(parent, leaf)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent, leaf);
        Err(unsupported())
    }
}

/// An open handle of this platform, whatever it is open on and however it
/// was opened: a `std` file, a `cap_std` file and a `cap_std` directory are
/// each one, so a read that needs only the handle takes any of them.
#[cfg(unix)]
pub(crate) trait Opened: std::os::fd::AsFd {}

#[cfg(unix)]
impl<T: std::os::fd::AsFd> Opened for T {}

/// An open handle of this platform, whatever it is open on and however it
/// was opened: a `std` file, a `cap_std` file and a `cap_std` directory are
/// each one, so a read that needs only the handle takes any of them.
#[cfg(windows)]
pub(crate) trait Opened: std::os::windows::io::AsRawHandle {}

#[cfg(windows)]
impl<T: std::os::windows::io::AsRawHandle> Opened for T {}

/// An open handle, on a platform this crate reads nothing from one of.
#[cfg(not(any(unix, windows)))]
pub(crate) trait Opened {}

#[cfg(not(any(unix, windows)))]
impl<T> Opened for T {}

/// What one name holds, with a handle of the entry where it is a regular
/// file or a directory ([`open_entry_at`]).
pub(crate) enum EntryAt {
    /// Nothing.
    Absent,
    /// A link or a special file. No handle of it is kept.
    Other,
    /// A regular file, open for its metadata alone.
    File(std::fs::File),
    /// A directory, open for its metadata alone.
    Directory(std::fs::File),
}

/// Look at `leaf` in `parent` without following a link, and open the regular
/// file or the directory found there for its metadata alone, as [`judge`]
/// opens a name: the handle reads and writes nothing, asks no permission of
/// the entry on Linux and Android, and never waits on it. The handle
/// answered is the entry the look saw: an entry that changed between the
/// look and the open is an error, never another entry's handle, and one
/// [`changed_at_open`] tells from every other failure.
pub(crate) fn open_entry_at(parent: &Dir, leaf: &OsStr) -> io::Result<EntryAt> {
    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags};
        use std::os::unix::fs::MetadataExt as _;

        let seen = match parent.symlink_metadata(leaf) {
            Ok(seen) => seen,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(EntryAt::Absent),
            Err(error) => return Err(error),
        };
        let kind = seen.file_type();
        if !(kind.is_dir() || kind.is_file()) {
            return Ok(EntryAt::Other);
        }
        let node = NodeId::from_metadata(&seen);
        // The flags of `judge`: `O_PATH` opens nothing and needs no
        // permission, and elsewhere `O_NONBLOCK` keeps a FIFO put at the
        // name since the look from holding the open.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        move_point!(EntryOpen)?;
        let handle = std::fs::File::from(openat(parent, leaf, flags, Mode::empty())?);
        let held = handle.metadata()?;
        if (held.dev(), held.ino()) != (node.dev, node.ino)
            || held.file_type().is_dir() != kind.is_dir()
            || held.file_type().is_file() != kind.is_file()
        {
            return Err(io::Error::other(ChangedAtOpen));
        }
        Ok(if kind.is_dir() {
            EntryAt::Directory(handle)
        } else {
            EntryAt::File(handle)
        })
    }
    #[cfg(windows)]
    {
        windows::open_entry(parent, leaf)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent, leaf);
        Err(unsupported())
    }
}

/// The error payload of [`open_entry_at`] for a name whose open found
/// another entry than the one its look saw.
#[cfg(unix)]
#[derive(Debug)]
struct ChangedAtOpen;

#[cfg(unix)]
impl std::fmt::Display for ChangedAtOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the entry at the name changed between its look and its open")
    }
}

#[cfg(unix)]
impl std::error::Error for ChangedAtOpen {}

/// Whether `error`, a failure of [`open_entry_at`], says that the name did
/// not hold, by the open, the entry the look saw there: the open found
/// another entry, or refused the name as a link, which the look saw none
/// of. Either way the look itself succeeded, and the failure tells what
/// the name holds; every other failure says nothing of it. Where the look
/// and the open are one call, no failure is of this kind.
pub(crate) fn changed_at_open(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        let refused_as_a_link = error
            .raw_os_error()
            .is_some_and(|code| names_a_symlink(rustix::io::Errno::from_raw_os_error(code)));
        refused_as_a_link
            || error
                .get_ref()
                .is_some_and(|inner| inner.is::<ChangedAtOpen>())
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// A regular file held by a handle that reads and writes nothing of it,
/// with the whole number that handle answered when it was opened
/// ([`pin_at`]). While the value lives the file's number is given to no
/// other file, whatever becomes of its names: a name that answers the same
/// number holds this file.
pub(crate) struct FilePin {
    number: FileNumber,
    _handle: std::fs::File,
}

impl FilePin {
    /// The pinned file's whole number, as its handle answered it.
    pub(crate) fn number(&self) -> FileNumber {
        self.number
    }
}

/// Pin the regular file `leaf` names in `parent`: the name is opened for
/// its metadata alone with no link followed ([`open_entry_at`]), and the
/// handle is kept only where the number read from the handle itself is
/// `expect`. Everything else is an error that pins nothing: a name that
/// holds no regular file, a handle that answers another number, and an open
/// or a read that fails. Nothing is written or synced.
pub(crate) fn pin_at(parent: &Dir, leaf: &OsStr, expect: FileNumber) -> io::Result<FilePin> {
    move_point!(PinOpen)?;
    let EntryAt::File(handle) = open_entry_at(parent, leaf)? else {
        return Err(io::Error::other("the name to pin holds no regular file"));
    };
    move_point!(PinNumber)?;
    let number = FileNumber::of_handle(&handle)?;
    if number != expect {
        return Err(io::Error::other(
            "the name to pin holds another file than the one expected",
        ));
    }
    Ok(FilePin {
        number,
        _handle: handle,
    })
}

#[cfg(not(any(unix, windows)))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "this platform has no file identity to compare",
    )
}

#[cfg(windows)]
mod windows {
    use super::{FileId, NodeId};
    use cap_std::fs::Dir;
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    /// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`.
    const SHARE_ALL: u32 = 7;

    /// Open `leaf` in `parent` for its metadata only, by the path of
    /// `parent`'s handle and the leaf ([`open_path`]).
    pub(super) fn open(parent: &Dir, leaf: &OsStr) -> io::Result<std::fs::File> {
        let mut path = crate::no_replace::handle_path(parent)?;
        path.push(leaf);
        open_path(&path)
    }

    /// Open the last component of `path` for its metadata only. No access
    /// right is asked for and every sharing mode is granted, so the handle
    /// refuses no other program's open, write, rename or delete while it is
    /// held. `FILE_FLAG_OPEN_REPARSE_POINT` opens a link itself, not its
    /// target, and `FILE_FLAG_BACKUP_SEMANTICS` lets a directory open, so
    /// each can be told from a file instead of failing the open.
    pub(super) fn open_path(path: &std::path::Path) -> io::Result<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }

    /// The whole number of the entry the handle `file` is: the serial
    /// number of its volume and its 128-bit file id (`FileIdInfo`).
    pub(super) fn number_of(file: &impl AsRawHandle) -> io::Result<super::FileNumber> {
        // SAFETY: an all-zero `FILE_ID_INFO` is a valid value of the
        // plain-data struct the call fills.
        let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
        let size =
            u32::try_from(std::mem::size_of::<FILE_ID_INFO>()).expect("FILE_ID_INFO is 24 bytes");
        // SAFETY: the handle stays open for the borrow of `file`, and `info`
        // is writable for `size` bytes, the size of the class asked for.
        let read = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                std::ptr::from_mut(&mut info).cast(),
                size,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(super::FileNumber::from_id_info(
            info.VolumeSerialNumber,
            info.FileId.Identifier,
        ))
    }

    /// The whole number of the entry the handle `file` is, and its kind
    /// from the handle's attributes (`FileBasicInfo`): a reparse point is a
    /// link of some kind, whatever else its attributes say.
    pub(super) fn numbered(
        file: &impl AsRawHandle,
    ) -> io::Result<(super::FileNumber, super::EntryKind3)> {
        // SAFETY: an all-zero `FILE_BASIC_INFO` is a valid value of the
        // plain-data struct the call fills.
        let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let size = u32::try_from(std::mem::size_of::<FILE_BASIC_INFO>())
            .expect("FILE_BASIC_INFO is a few dozen bytes");
        // SAFETY: the handle stays open for the borrow of `file`, and `basic`
        // is writable for `size` bytes, the size of the class asked for.
        let read = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_mut(&mut basic).cast(),
                size,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        let reparse = basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        let directory = basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let kind = super::EntryKind3::of(directory && !reparse, !directory && !reparse);
        Ok((number_of(file)?, kind))
    }

    fn information(file: &impl AsRawHandle) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        // SAFETY: an all-zero `BY_HANDLE_FILE_INFORMATION` is a valid value
        // of the plain-data struct the call fills.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle stays open for the borrow of `file`, and `info`
        // is writable for the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    fn node(info: &BY_HANDLE_FILE_INFORMATION) -> NodeId {
        NodeId {
            volume: info.dwVolumeSerialNumber,
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        }
    }

    pub(super) fn file_of(file: &impl AsRawHandle) -> io::Result<Option<FileId>> {
        let info = information(file)?;
        if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Ok(None);
        }
        // SAFETY: an all-zero `FILE_BASIC_INFO` is a valid value of the
        // plain-data struct the call fills.
        let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let size = u32::try_from(std::mem::size_of::<FILE_BASIC_INFO>())
            .expect("FILE_BASIC_INFO is a few dozen bytes");
        // SAFETY: the handle stays open for the borrow of `file`, and `basic`
        // is writable for `size` bytes, the size of the class asked for.
        let read = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_mut(&mut basic).cast(),
                size,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        let written = (i64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
            | i64::from(info.ftLastWriteTime.dwLowDateTime);
        Ok(Some(super::seen(FileId {
            node: node(&info),
            len: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
            modified: (written, 0),
            changed: (basic.ChangeTime, 0),
        })))
    }

    pub(super) fn node_of(file: &impl AsRawHandle) -> io::Result<NodeId> {
        Ok(super::seen_node(node(&information(file)?)))
    }

    /// Which entry the handle `file` is, read straight from its file
    /// information and nothing else.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn raw_node_of(file: &impl AsRawHandle) -> io::Result<NodeId> {
        Ok(node(&information(file)?))
    }

    pub(super) fn dir_of(file: &std::fs::File) -> io::Result<Option<NodeId>> {
        let info = information(file)?;
        let directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let reparse = info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        Ok((directory && !reparse).then(|| node(&info)))
    }

    /// Open `leaf` in `parent` as [`open`] does and tell what it is from
    /// that one handle, which is both the look and what is kept: a reparse
    /// point is a link of some kind and its handle is dropped.
    pub(super) fn open_entry(parent: &Dir, leaf: &OsStr) -> io::Result<super::EntryAt> {
        use super::EntryAt;

        let file = match open(parent, leaf) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(EntryAt::Absent),
            Err(error) => return Err(error),
        };
        let attributes = information(&file)?.dwFileAttributes;
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(EntryAt::Other);
        }
        Ok(if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            EntryAt::Directory(file)
        } else {
            EntryAt::File(file)
        })
    }

    /// Open `leaf` in `parent` once, without following a reparse point, and
    /// keep that handle as the [`Dir`] when it is the directory `node`, read
    /// from the handle itself: a reparse point, anything that is not a
    /// directory, another directory and an absent name are `Ok(None)`. The
    /// open asks what `cap_std`'s own directory open asks, read access,
    /// `FILE_FLAG_BACKUP_SEMANTICS` and sharing of read and write only, so
    /// the handle serves a `Dir` as one from `Dir::open_dir` does.
    /// `FILE_SHARE_DELETE` is withheld, as `cap_std` withholds it, so the
    /// directory cannot be renamed or removed while it is held: `cap_std`
    /// carries out operations below a directory handle through the handle's
    /// path, and [`crate::no_replace::handle_path`] names what is below it
    /// the same way, so that path must keep naming this directory.
    pub(super) fn open_dir(parent: &Dir, leaf: &OsStr, node: NodeId) -> io::Result<Option<Dir>> {
        use std::os::windows::fs::OpenOptionsExt as _;
        let mut path = crate::no_replace::handle_path(parent)?;
        path.push(leaf);
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path);
        let file = match opened {
            Ok(file) => file,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        Ok((dir_of(&file)? == Some(node)).then(|| Dir::from_std_file(file)))
    }

    /// Open `leaf` in `parent` as [`open`] does and read the identity of the
    /// regular file it is from that one handle, which the caller keeps.
    pub(super) fn judge(
        parent: &Dir,
        leaf: &OsStr,
    ) -> Result<(std::fs::File, FileId), super::Unjudged> {
        use super::Unjudged;

        let file = open(parent, leaf).map_err(Unjudged::Io)?;
        let info = information(&file).map_err(Unjudged::Io)?;
        // A reparse point is a link of some kind, a directory junction
        // included, and is never written through.
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(Unjudged::Special("symlink"));
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(Unjudged::Directory);
        }
        match file_of(&file).map_err(Unjudged::Io)? {
            Some(id) => Ok((file, id)),
            None => Err(Unjudged::Special("unknown")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as stdfs;

    fn open(tmp: &tempfile::TempDir) -> Dir {
        Dir::open_ambient_dir(tmp.path(), cap_std::ambient_authority()).unwrap()
    }

    #[test]
    fn a_file_is_itself_until_it_is_written_replaced_or_relinked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        stdfs::write(tmp.path().join("a"), "one").unwrap();
        let first = file_at(&dir, OsStr::new("a")).unwrap().unwrap();
        assert_eq!(file_at(&dir, OsStr::new("a")).unwrap(), Some(first));

        // A rename keeps the file and its content marks; only the change
        // time moves, which `same_file_unwritten` leaves out.
        stdfs::rename(tmp.path().join("a"), tmp.path().join("b")).unwrap();
        let renamed = file_at(&dir, OsStr::new("b")).unwrap().unwrap();
        assert!(first.same_file_unwritten(&renamed));
        assert_eq!(first.node(), renamed.node());

        // Another file of the same length at the name is another file.
        stdfs::write(tmp.path().join("c"), "two").unwrap();
        let other = file_at(&dir, OsStr::new("c")).unwrap().unwrap();
        assert!(!first.same_file_unwritten(&other));

        // A longer text in place is the same node, written.
        stdfs::write(tmp.path().join("b"), "longer").unwrap();
        let written = file_at(&dir, OsStr::new("b")).unwrap().unwrap();
        assert_eq!(first.node(), written.node());
        assert!(!first.same_file_unwritten(&written));
    }

    /// The strict comparison asks the change time beside the file, its
    /// length and its modification time, and a change time of zero, which
    /// is unreadable, never holds; the ordinary comparison leaves the change
    /// time out.
    #[test]
    fn a_strict_comparison_asks_a_readable_change_time() {
        let at = FileId {
            node: NodeId {
                #[cfg(unix)]
                dev: 1,
                #[cfg(unix)]
                ino: 2,
                #[cfg(windows)]
                volume: 1,
                #[cfg(windows)]
                index: 2,
            },
            len: 3,
            modified: (4, 5),
            changed: (6, 7),
        };
        let changed = FileId {
            changed: (6, 8),
            ..at
        };
        let retimed = FileId {
            modified: (4, 6),
            ..at
        };
        let unreadable = FileId {
            changed: (0, 0),
            ..at
        };
        let compare = |a: &FileId, b: &FileId| (a.same_file_unwritten(b), a.same_file_unchanged(b));

        assert_eq!(
            [
                compare(&at, &at),
                compare(&at, &changed),
                compare(&at, &retimed),
                compare(&at, &unreadable),
                compare(&unreadable, &at),
                compare(&unreadable, &unreadable),
            ],
            [
                (true, true),
                (true, false),
                (false, false),
                (true, false),
                (true, false),
                (true, false),
            ],
            "(ordinary, strict) for: the same marks, another change time, another \
             modification time, an unreadable change time later, earlier, and on both"
        );
    }

    /// Write `body`, of the file's length, over the file at `path` in place
    /// and put its modification time back, until a look at the name reads
    /// another change time than `judged`'s, and answer that look. A file
    /// system whose change-time clock is coarser than the time since the
    /// judgment (Windows, a coarse clock) can stamp the first write with the
    /// judged change time, so the same write is repeated until it moves, for
    /// at most 2 s; the caller asserts it moved.
    fn rewrite_in_place_keeping_the_time(
        dir: &Dir,
        path: &std::path::Path,
        body: &[u8],
        judged: FileId,
    ) -> FileId {
        use std::io::Write as _;
        use std::time::{Duration, Instant};

        let modified = stdfs::metadata(path).unwrap().modified().unwrap();
        let leaf = path.file_name().unwrap();
        let bound = Instant::now() + Duration::from_secs(2);
        loop {
            let mut file = stdfs::OpenOptions::new().write(true).open(path).unwrap();
            file.write_all(body).unwrap();
            file.set_modified(modified).unwrap();
            drop(file);
            let now = file_at(dir, leaf).unwrap().unwrap();
            if now.changed != judged.changed || Instant::now() >= bound {
                return now;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A write in place that keeps the file's length and puts its
    /// modification time back moves only its change time. A strict judgment
    /// refuses that file at both looks that compare a judgment, the judged
    /// look and the judged replace's last look, and its replace leaves the
    /// rewritten bytes at the name; an ordinary judgment of the same file
    /// takes it for the judged file at both, and its replace lands.
    #[test]
    fn a_strict_judgment_refuses_a_rewrite_in_place_with_its_time_put_back() {
        use crate::rooted_fs::{JudgedLook, RootedFs};

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.txt");
        stdfs::write(&path, "judged").unwrap();
        let rooted = RootedFs::open(tmp.path().to_path_buf(), 1 << 20).unwrap();
        let ordinary = rooted.judge_file("a.txt").unwrap();
        let strict = rooted.judge_file("a.txt").unwrap().strict();
        assert_eq!(
            strict.id, ordinary.id,
            "two judgments of one unwritten file"
        );

        let rewritten = rewrite_in_place_keeping_the_time(&open(&tmp), &path, b"JUDGED", strict.id);
        assert_eq!(
            (
                ordinary.id.same_file_unwritten(&rewritten),
                rewritten.changed == ordinary.id.changed,
            ),
            (true, false),
            "(the same file, length and modification time; the same change time) after the \
             rewrite: {:?} then {rewritten:?}",
            ordinary.id
        );

        let looks = (
            matches!(rooted.judged_look("a.txt", &strict), Ok(JudgedLook::Moved)),
            matches!(
                rooted.judged_look("a.txt", &ordinary),
                Ok(JudgedLook::Live { .. })
            ),
        );
        let stage = |body: &'static [u8]| {
            rooted
                .stage_atomic_stream("a.txt", crate::AtomicWriteKind::Bytes, move |sink| {
                    sink.write_chunk(body)
                })
                .unwrap()
        };
        let strict_replace = rooted.commit_staged_judged(stage(b"strict"), strict);
        let after_strict = stdfs::read_to_string(&path).unwrap();
        let ordinary_replace = rooted
            .commit_staged_judged(stage(b"plain!"), ordinary)
            .map(|stat| stat.size)
            .map_err(|error| error.to_string());
        let after_ordinary = stdfs::read_to_string(&path).unwrap();

        assert_eq!(
            (
                looks,
                matches!(strict_replace, Err(crate::ChanError::WriteConflict { .. })),
                after_strict.as_str(),
                ordinary_replace,
                after_ordinary.as_str(),
            ),
            ((true, true), true, "JUDGED", Ok(6), "plain!"),
            "((the strict look moved, the ordinary look live), the strict replace refused as \
             a conflict, the file after it, the ordinary replace's size, the file after it)"
        );
    }

    /// Another file takes the name between the judgment's open and its read
    /// of the identity: the judgment is of the file the open found, and a
    /// replace judged that way refuses to publish over the other file.
    #[test]
    #[cfg(unix)]
    fn a_judgment_is_of_the_file_its_open_found() {
        use std::cell::Cell;
        use std::rc::Rc;

        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let swap = |text: &'static str, fired: &Rc<Cell<bool>>| {
            let (root, fired) = (tmp.path().to_path_buf(), Rc::clone(fired));
            move || {
                stdfs::write(root.join("b"), text).unwrap();
                stdfs::rename(root.join("b"), root.join("a")).unwrap();
                fired.set(true);
            }
        };
        stdfs::write(tmp.path().join("a"), "one").unwrap();
        let opened = file_at(&dir, OsStr::new("a")).unwrap().unwrap();
        let fired = Rc::new(Cell::new(false));
        judge_hooks::after_open(swap("two", &fired));

        let judgment = judge(&dir, OsStr::new("a")).unwrap();

        assert!(fired.get());
        // The swap unlinked the opened file, which moved only its change
        // time.
        assert!(judgment.id.same_file_unwritten(&opened), "{judgment:?}");
        let now = file_at(&dir, OsStr::new("a")).unwrap().unwrap();
        assert!(!judgment.still_holds(&now));
        drop(judgment);

        let mini = crate::MiniWorkspace::open(tmp.path(), tmp.path(), 1024).unwrap();
        let fired = Rc::new(Cell::new(false));
        judge_hooks::after_open(swap("three", &fired));
        let replaced =
            mini.write_atomic_stream_judged("a", crate::AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"mine")
            });

        assert!(fired.get());
        assert!(
            matches!(replaced, Err(crate::ChanError::WriteConflict { .. })),
            "{replaced:?}"
        );
        assert_eq!(
            stdfs::read_to_string(tmp.path().join("a")).unwrap(),
            "three"
        );
    }

    #[test]
    #[cfg(unix)]
    fn only_a_regular_file_has_a_file_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        stdfs::create_dir(tmp.path().join("d")).unwrap();
        stdfs::write(tmp.path().join("f"), "x").unwrap();
        std::os::unix::fs::symlink("f", tmp.path().join("l")).unwrap();

        assert_eq!(file_at(&dir, OsStr::new("d")).unwrap(), None);
        assert_eq!(file_at(&dir, OsStr::new("l")).unwrap(), None);
        assert!(file_at(&dir, OsStr::new("f")).unwrap().is_some());
        assert!(dir_at(&dir, OsStr::new("d")).unwrap().is_some());
        assert_eq!(dir_at(&dir, OsStr::new("f")).unwrap(), None);
        assert_eq!(dir_at(&dir, OsStr::new("l")).unwrap(), None);
        assert_eq!(
            file_at(&dir, OsStr::new("absent")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// The pass-through open answers the directory it is asked for and
    /// nothing else: not a symlink at the name, even one to that very
    /// directory, and not another directory.
    #[test]
    #[cfg(unix)]
    fn a_pass_through_open_follows_no_link_and_answers_only_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        stdfs::create_dir(tmp.path().join("d")).unwrap();
        stdfs::create_dir(tmp.path().join("other")).unwrap();
        std::os::unix::fs::symlink("d", tmp.path().join("l")).unwrap();
        let node = dir_at(&dir, OsStr::new("d")).unwrap().unwrap();

        let opened = pass_dir_at(&dir, OsStr::new("d"), node).unwrap();
        assert_eq!(opened.map(|d| dir_node(&d).unwrap()), Some(node));
        assert!(
            pass_dir_at(&dir, OsStr::new("l"), node).unwrap().is_none(),
            "a symlink to the directory"
        );
        assert!(
            pass_dir_at(&dir, OsStr::new("other"), node)
                .unwrap()
                .is_none(),
            "another directory"
        );
        assert!(pass_dir_at(&dir, OsStr::new("absent"), node)
            .unwrap()
            .is_none());
    }

    /// A directory this process may search but not list (mode `0111`) is
    /// refused by [`open_dir_at`] and opened by the pass-through open, whose
    /// handle then looks at a name inside it and opens it.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    fn a_pass_through_open_asks_only_search_permission() {
        use std::os::unix::fs::PermissionsExt as _;

        /// Puts the directory back to `0755` when dropped, an assertion's
        /// unwind included, so the temporary directory can be removed.
        struct ModeRestore(std::path::PathBuf);
        impl Drop for ModeRestore {
            fn drop(&mut self) {
                let _ = stdfs::set_permissions(&self.0, stdfs::Permissions::from_mode(0o755));
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let shared = tmp.path().join("shared");
        stdfs::create_dir_all(shared.join("in")).unwrap();
        let node = dir_at(&dir, OsStr::new("shared")).unwrap().unwrap();
        let _restore = ModeRestore(shared.clone());
        stdfs::set_permissions(&shared, stdfs::Permissions::from_mode(0o111)).unwrap();
        if stdfs::read_dir(&shared).is_ok() {
            // Root, or a holder of `CAP_DAC_OVERRIDE`, lists it anyway.
            eprintln!("SKIPPED: this process lists a 0o111 directory");
            return;
        }
        match open_dir_at(&dir, OsStr::new("shared"), node) {
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
            Ok(opened) => panic!("a readable open of a 0o111 directory: {opened:?}"),
        }

        let passed = pass_dir_at(&dir, OsStr::new("shared"), node)
            .unwrap()
            .expect("the search-only directory");
        assert_eq!(dir_node(&passed).unwrap(), node);
        let inner = dir_at(&passed, OsStr::new("in"))
            .unwrap()
            .expect("the directory inside it");
        let opened = open_dir_at(&passed, OsStr::new("in"), inner)
            .unwrap()
            .expect("the directory inside it, opened");
        assert_eq!(dir_node(&opened).unwrap(), inner);
    }
}
