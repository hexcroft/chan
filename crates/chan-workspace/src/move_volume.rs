//! The volume a move runs on: what one open handle says of where its entry
//! lives, and whether a move between two names of a workspace has entries a
//! record could name across a restart.
//!
//! A [`RawDomain`] is one read of one handle, as the platform answers it and
//! with nothing concluded from it. [`classify_walks`] judges the reads of a
//! root and of every folder and entry on the way to the two names, and takes
//! them as values, so the three platforms' shapes are judged alike on any
//! host. Only a move whose every read lies in the root's own domain, on a
//! filesystem whose entry numbers outlive a restart and with every identity
//! the system was asked for answered, is [`MoveArm::Stable`].

use std::io;

use crate::error::{ChanError, Result};
use crate::file_identity::{FileNumber, Opened};
use crate::move_intent::Stamp;

/// The `f_type` of ext2, ext3 and ext4.
const EXT4_MAGIC: i64 = 0xEF53;
/// The `f_type` of btrfs.
const BTRFS_MAGIC: i64 = 0x9123_683E;

/// How a move between two names of a workspace is carried out
/// ([`MoveClass`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MoveArm {
    /// Both names, and every folder on the way to each, lie in the domain of
    /// the workspace root, on ext4, btrfs, local APFS or NTFS, and every
    /// identity the system was asked for was answered: the entries of the
    /// move can be named in a record and recognized after a restart.
    Stable,
    /// Anything else that can be moved at all: a filesystem that is none of
    /// those, an identity the system does not answer, a link or anything but
    /// a folder on the way to a name, a source that is a link or a special
    /// file, or both names behind one same mount below the root. Nothing
    /// about such a move can be recognized after a restart.
    Fallback,
}

/// The way one move is carried out, as [`MoveClass::classify`] found it for
/// its two names at the time of that call. The value keeps which move it
/// was found for and what the call read of the way to its destination, for
/// the plan of that move to hold the tree to.
#[derive(Debug)]
pub struct MoveClass {
    pub(crate) arm: MoveArm,
    /// The source the class was found for, a root-relative path as it is
    /// stored.
    pub(crate) from: String,
    /// The destination the class was found for, spelled as `from` is.
    pub(crate) to: String,
    /// The read of the workspace root's volume the class was judged by.
    pub(crate) root: RawDomain,
    /// How much of the path of the destination's folder existed, in bytes
    /// of `to`: the end of the nearest folder on the way to the
    /// destination that was there, zero for the root. Every folder past it
    /// was made since, and was never read.
    pub(crate) ancestor: usize,
}

impl MoveClass {
    /// How the move is carried out.
    pub fn arm(&self) -> MoveArm {
        self.arm
    }
}

/// The entry a move is planned for, as its record names it: the workspace
/// root the plan ran under, by what names that root in a record and by its
/// directory's whole number, and the entry's own whole number, on the
/// root's device or volume.
#[derive(Clone, Debug)]
pub struct MoveWitness {
    pub(crate) root: RootFields,
    pub(crate) root_number: FileNumber,
    pub(crate) entry: FileNumber,
}

impl MoveWitness {
    /// The witness of the entry numbered `entry` under the workspace root
    /// whose volume reads as `root` and whose directory is numbered
    /// `root_number`. An error where a record cannot name that root
    /// ([`RootFields::live`]), and where the entry is not on the root's
    /// device or volume: a record puts the entry it moves there.
    pub(crate) fn capture(
        root: &RawDomain,
        root_number: FileNumber,
        entry: FileNumber,
    ) -> Result<Self> {
        let Some(fields) = RootFields::live(root, &root_number) else {
            return Err(ChanError::Io(
                "the workspace root is on a volume no move record can name".to_string(),
            ));
        };
        if entry.device() != root_number.device() {
            return Err(ChanError::Io(format!(
                "the entry numbered {entry} is not on the device of the workspace root, numbered \
                 {root_number}"
            )));
        }
        Ok(Self {
            root: fields,
            root_number,
            entry,
        })
    }

    /// Whether the live entry numbered `entry` is the one this witness
    /// records, under a live root numbered `root_number`, by the rule that
    /// outlives a restart ([`stamp_proves`]): the witness puts its entry on
    /// the device of its own root, the live entry is on the live root's,
    /// and the inode, or the whole file id, is the recorded one. No
    /// recorded device is compared with a live one. Whether the live root
    /// is the witness's root ([`root_matches`]) and whether the entry is of
    /// the kind the move recorded are its caller's to ask.
    pub(crate) fn replays(&self, root_number: &FileNumber, entry: &FileNumber) -> bool {
        let rooted = self.entry.device() == self.root_number.device();
        stamp_proves(&self.entry.stamp(), rooted, entry, root_number)
    }
}

/// What one open handle says of where its entry lives: one read, as the
/// platform answers it, with no verdict in it. A value of any shape exists
/// on every platform, so that each platform's rules are judged on any host.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "test-hooks")),
    expect(dead_code, reason = "only the host platform constructs its domain")
)]
pub enum RawDomain {
    /// Linux: `fstatfs` and `statx` of the handle.
    Linux {
        /// The filesystem's magic number (`f_type`), as its 32 bits.
        magic: i64,
        /// The filesystem id (`f_fsid`), its two words.
        fsid: [u32; 2],
        /// The id of the mount the entry is reached through, where the
        /// kernel returned one.
        mount_id: Option<u64>,
        /// The id of the subvolume that holds the entry, where the kernel
        /// returned one.
        subvol: Option<u64>,
        /// The device of the entry.
        dev: u64,
        /// The inode of the entry, zero where the kernel returned none.
        ino: u64,
    },
    /// macOS: `fstatfs`, `fstat` and the volume's UUID attribute.
    Mac {
        /// The filesystem's type name, `apfs` for APFS.
        fs_type: String,
        /// Whether the volume is local, not a network one.
        local: bool,
        /// The device of the entry.
        dev: u64,
        /// The inode of the entry.
        ino: u64,
        /// The volume's UUID, where the entry is on local APFS and its
        /// volume answered one.
        volume_uuid: Option<[u8; 16]>,
    },
    /// Windows: the volume information, the final path's volume name and
    /// the file id information of the handle.
    Windows {
        /// The filesystem's name, `NTFS` for NTFS.
        fs_name: String,
        /// The volume's GUID in lowercase with its hyphens and no braces,
        /// where the system answered one for this handle.
        volume_guid: Option<String>,
        /// The volume's 64-bit serial number.
        serial: u64,
        /// The entry's 128-bit file id, its bytes as the volume gives them.
        id: [u8; 16],
    },
    /// A platform whose volumes are not read, or a handle whose volume
    /// answers no file id on Windows.
    Other,
}

/// What the reads of one move's two walks come to ([`classify_walks`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Classified {
    /// [`MoveArm::Stable`].
    Stable,
    /// [`MoveArm::Fallback`].
    Fallback,
    /// The two names are on two mounts for certain: no rename moves an
    /// entry between them.
    CrossDevice,
}

/// Read where the entry `handle` is open on lives: its filesystem, its
/// mount or volume, and its own device and number. The handle may be open
/// on a directory or a file and may be one opened for metadata alone. The
/// read asks the system about the handle alone, with no ioctl and no sync:
/// it looks at no name, under the root or anywhere else, and opens nothing.
/// An identity the system does not answer is absent from the value; a call
/// that fails otherwise is the error, named for the call.
pub(crate) fn read_domain(handle: &impl Opened) -> io::Result<RawDomain> {
    #[cfg(target_os = "linux")]
    {
        linux::read(handle)
    }
    #[cfg(target_os = "macos")]
    {
        mac::read(handle)
    }
    #[cfg(windows)]
    {
        windows::read(handle)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = handle;
        Ok(RawDomain::Other)
    }
}

/// Whether `other` lies in the domain of `root`. Linux requires the same
/// device, filesystem type, mount id, nonzero filesystem id and subvolume
/// id (or none on either side). macOS requires the same device, locality
/// and nonempty filesystem type. On local APFS the root must have a volume
/// UUID and any UUID the other handle answers must match it. Elsewhere on
/// macOS the UUIDs must match or both be absent. Windows requires one
/// filesystem name, volume GUID and serial number.
pub(crate) fn same_domain(root: &RawDomain, other: &RawDomain) -> bool {
    match (root, other) {
        (
            RawDomain::Linux {
                magic,
                dev,
                fsid,
                mount_id,
                subvol,
                ..
            },
            RawDomain::Linux {
                magic: other_magic,
                dev: other_dev,
                fsid: other_fsid,
                mount_id: other_mount,
                subvol: other_subvol,
                ..
            },
        ) => {
            magic == other_magic
                && dev == other_dev
                && mount_id.is_some()
                && mount_id == other_mount
                && *fsid != [0, 0]
                && fsid == other_fsid
                && subvol == other_subvol
        }
        (
            RawDomain::Mac {
                fs_type,
                local,
                dev,
                volume_uuid,
                ..
            },
            RawDomain::Mac {
                fs_type: other_type,
                local: other_local,
                dev: other_dev,
                volume_uuid: other_uuid,
                ..
            },
        ) => {
            let uuid_matches = if fs_type == "apfs" && *local {
                volume_uuid.is_some() && other_uuid.is_none_or(|uuid| Some(uuid) == *volume_uuid)
            } else {
                volume_uuid == other_uuid
            };
            dev == other_dev
                && *local == *other_local
                && !fs_type.is_empty()
                && fs_type == other_type
                && uuid_matches
        }
        (
            RawDomain::Windows {
                fs_name,
                volume_guid,
                serial,
                ..
            },
            RawDomain::Windows {
                fs_name: other_name,
                volume_guid: other_guid,
                serial: other_serial,
                ..
            },
        ) => {
            fs_name == other_name
                && volume_guid.is_some()
                && volume_guid == other_guid
                && serial == other_serial
        }
        _ => false,
    }
}

/// Whether two reads are on two mounts for certain, so that no rename moves
/// an entry from one to the other: on Linux two mount ids, both answered; on
/// macOS two devices; on Windows two volume serial numbers, or two volume
/// GUIDs where both were answered. A subvolume or a filesystem id that
/// differs under one mount id tells nothing apart here: whether an entry
/// moves inside one mount is the system's own rename to allow or refuse. A
/// read with its mount unanswered is apart from nothing.
fn apart(one: &RawDomain, other: &RawDomain) -> bool {
    match (one, other) {
        (
            RawDomain::Linux {
                mount_id: Some(mount),
                ..
            },
            RawDomain::Linux {
                mount_id: Some(other_mount),
                ..
            },
        ) => mount != other_mount,
        (RawDomain::Mac { dev, .. }, RawDomain::Mac { dev: other_dev, .. }) => dev != other_dev,
        (
            RawDomain::Windows {
                volume_guid,
                serial,
                ..
            },
            RawDomain::Windows {
                volume_guid: other_guid,
                serial: other_serial,
                ..
            },
        ) => {
            serial != other_serial
                || (volume_guid.is_some() && other_guid.is_some() && volume_guid != other_guid)
        }
        _ => false,
    }
}

/// The name a move record gives the filesystem of `root`, for the four a
/// stable move runs on: `ext4` (ext2 and ext3 share its magic number),
/// `btrfs`, `apfs` for local APFS, and `ntfs`. Any other filesystem has
/// none.
pub(crate) fn label(root: &RawDomain) -> Option<&'static str> {
    match root {
        RawDomain::Linux {
            magic: EXT4_MAGIC, ..
        } => Some("ext4"),
        RawDomain::Linux {
            magic: BTRFS_MAGIC, ..
        } => Some("btrfs"),
        RawDomain::Mac {
            fs_type,
            local: true,
            ..
        } if fs_type == "apfs" => Some("apfs"),
        RawDomain::Windows { fs_name, .. } if fs_name == "NTFS" => Some("ntfs"),
        _ => None,
    }
}

/// Judge the reads of one move: `root` is the read of the workspace root,
/// `from` the reads of each folder on the way to the source and then of the
/// source itself, and `to` the reads of each folder that exists on the way
/// to the destination, each nearest the root first. It reads nothing.
///
/// The move is `Stable` where every read lies in the root's domain
/// ([`same_domain`]), the root's filesystem has a [`label`], and what that
/// platform's records need beside it was answered: on Linux and macOS an
/// inode that is not zero at every read, on Linux the device of the root
/// at every read as well, and on macOS the root's volume
/// UUID. Where a read leaves the root's domain, the move is `CrossDevice`
/// if its two ends, the last read of each walk, are on two mounts for
/// certain, and `Fallback` if that cannot be said: both ends behind one
/// same mount, two subvolumes of one mount, or a mount that was not
/// answered.
pub(crate) fn classify_walks(root: &RawDomain, from: &[RawDomain], to: &[RawDomain]) -> Classified {
    let mut reads = std::iter::once(root).chain(from).chain(to);
    if reads.all(|read| same_domain(root, read)) {
        return if witnessable(root, from, to) {
            Classified::Stable
        } else {
            Classified::Fallback
        };
    }
    let source = from.last().unwrap_or(root);
    let destination = to.last().unwrap_or(root);
    if apart(source, destination) {
        Classified::CrossDevice
    } else {
        Classified::Fallback
    }
}

/// Whether a record could name the entries of a move whose reads all lie in
/// the domain of `root`.
fn witnessable(root: &RawDomain, from: &[RawDomain], to: &[RawDomain]) -> bool {
    if label(root).is_none() {
        return false;
    }
    let mut reads = std::iter::once(root).chain(from).chain(to);
    match root {
        RawDomain::Linux { .. } | RawDomain::Mac { .. } => reads.all(|read| {
            matches!(read, RawDomain::Linux { ino, .. } | RawDomain::Mac { ino, .. } if *ino != 0)
        }),
        RawDomain::Windows { .. } => true,
        RawDomain::Other => false,
    }
}

/// What a move record says of the workspace root it was written under: the
/// root half of the record's identity, with no device in it, since a device
/// number does not outlive a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RootFields {
    /// The record's name for the root's filesystem ([`label`]).
    pub(crate) fs: String,
    /// The root directory's inode in decimal, or its 128-bit file id as 32
    /// lowercase hex digits: as a record's stamp spells an entry.
    pub(crate) root_id: String,
    /// What names the root's volume.
    pub(crate) volume: RootVolume,
    /// The subvolume that holds the root, where the record has one.
    pub(crate) subvol: Option<u64>,
}

/// What names a volume in a move record, by the platform that wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RootVolume {
    /// Linux: the two words of the filesystem id.
    Fsid([u32; 2]),
    /// macOS: the volume's UUID in lowercase, as five groups of hex digits
    /// with hyphens between.
    Uuid(String),
    /// Windows: the volume's GUID, spelled as
    /// [`RawDomain::Windows`] spells it, and its serial number.
    Guid { guid: String, serial: u64 },
}

impl RootFields {
    /// What a record written now would say of the live root: `root` is the
    /// read of the root's domain and `root_number` the root directory's
    /// number. `None` where a record cannot name this root: its filesystem
    /// has no [`label`], or its volume answered no identity.
    pub(crate) fn live(root: &RawDomain, root_number: &FileNumber) -> Option<Self> {
        let (volume, subvol) = match root {
            RawDomain::Linux { fsid, subvol, .. } => (RootVolume::Fsid(*fsid), *subvol),
            RawDomain::Mac { volume_uuid, .. } => {
                (RootVolume::Uuid(uuid_text(volume_uuid.as_ref()?)), None)
            }
            RawDomain::Windows {
                volume_guid,
                serial,
                ..
            } => {
                let guid = volume_guid.clone()?;
                (
                    RootVolume::Guid {
                        guid,
                        serial: *serial,
                    },
                    None,
                )
            }
            RawDomain::Other => return None,
        };
        Some(Self {
            fs: label(root)?.to_string(),
            root_id: root_number.stamp().id,
            volume,
            subvol,
        })
    }
}

/// A UUID as a move record spells it: lowercase hex digits in groups of 8,
/// 4, 4, 4 and 12, with hyphens between.
fn uuid_text(uuid: &[u8; 16]) -> String {
    let mut text = String::with_capacity(36);
    for (at, byte) in uuid.iter().enumerate() {
        if matches!(at, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Whether the live root is the one a record was written under: `recorded`
/// is the record's root half, `root` the read of the live root's domain and
/// `root_number` the live root directory's number. The filesystem's name,
/// the root's inode or file id, and the volume's filesystem id, UUID, or
/// GUID and serial number must each be the live root's. A subvolume the
/// record holds must be the live root's too, so a live root that answers
/// none does not match it. A record that holds none was written where the
/// system answered none and says nothing of the live root's subvolume:
/// that the live reads of one walk agree with one another is
/// [`same_domain`]'s to say, of each of them against the root's. No device
/// is compared.
pub(crate) fn root_matches(
    recorded: &RootFields,
    root: &RawDomain,
    root_number: &FileNumber,
) -> bool {
    let RootFields {
        fs,
        root_id,
        volume,
        subvol,
    } = recorded;
    RootFields::live(root, root_number).is_some_and(|live| {
        live.fs == *fs
            && live.root_id == *root_id
            && live.volume == *volume
            && subvol.is_none_or(|recorded| live.subvol == Some(recorded))
    })
}

/// Whether the live entry numbered `live` is the one a record stamped as
/// `recorded`, under a live root numbered `live_root`. The rule is relative
/// to the root, because a device number does not outlive a restart: the
/// record must put the entry on the device of its own root (`rooted`), the
/// live entry must be on the device, or the volume, of the live root, and
/// the inode, or the whole 128-bit file id, must be the recorded one. A
/// recorded device is never compared with a live one. Whether the live root
/// is the record's root is [`root_matches`]'s to say.
pub(crate) fn stamp_proves(
    recorded: &Stamp,
    rooted: bool,
    live: &FileNumber,
    live_root: &FileNumber,
) -> bool {
    rooted && live.device() == live_root.device() && live.stamp().id == recorded.id
}

/// The failure of one call to the system, named for the call.
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn failed(call: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{call}: {error}"))
}

/// The Windows error codes that tell a volume that does not answer a query
/// from a query that failed: `ERROR_INVALID_FUNCTION`,
/// `ERROR_PATH_NOT_FOUND`, `ERROR_NOT_SUPPORTED`, `ERROR_INVALID_PARAMETER`.
#[cfg(any(windows, test))]
const INVALID_FUNCTION: i32 = 1;
#[cfg(any(windows, test))]
const PATH_NOT_FOUND: i32 = 3;
#[cfg(any(windows, test))]
const NOT_SUPPORTED: i32 = 50;
#[cfg(any(windows, test))]
const INVALID_PARAMETER: i32 = 87;

/// What a failed query of the volume behind a handle means on Windows.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// The volume does not answer queries of this kind: there is nothing to
    /// read, which is not a failure.
    Unanswered,
    /// The handle has no path of the form asked for. For the path in its
    /// volume GUID form that is a volume with no GUID; for any other query
    /// it is a failure.
    NoSuchPath,
    /// The query failed.
    Failed,
}

/// What the error code of a failed query of a handle's volume means on
/// Windows ([`Refused`]). Only the codes a filesystem answers for a query it
/// does not implement are `Unanswered`; an error with no code, and every
/// other code, is a failure.
#[cfg(any(windows, test))]
fn refused(code: Option<i32>) -> Refused {
    match code {
        Some(INVALID_FUNCTION | NOT_SUPPORTED | INVALID_PARAMETER) => Refused::Unanswered,
        Some(PATH_NOT_FOUND) => Refused::NoSuchPath,
        _ => Refused::Failed,
    }
}

/// The macOS error codes of a volume that does not answer an attribute
/// asked of it: `EINVAL`, `ENOTSUP`.
#[cfg(any(target_os = "macos", test))]
const MAC_INVALID: i32 = 22;
#[cfg(any(target_os = "macos", test))]
const MAC_NOT_SUPPORTED: i32 = 45;

/// The UUID of the volume a macOS handle is open on, for the read of that
/// handle: `fs_type` and `local` are what `fstatfs` of the handle said of
/// its filesystem, and `ask` asks the system for the volume's UUID through
/// that same handle, answering none where the system's answer holds none.
///
/// Only a handle on local APFS is asked. For any other filesystem, and for
/// APFS that is not local, there is no UUID and `ask` is not called: nothing
/// about such a volume can fail here, and it is classified by what `fstatfs`
/// said of it. No path is resolved and nothing is opened for any handle:
/// macOS answers a volume's attributes through any handle open on the
/// volume, the volume's root or not, from release 10.15 on. An older
/// release answers them for the volume's root directory alone and refuses
/// every other handle with `EINVAL`.
///
/// Asked, a volume that does not answer the attribute (`EINVAL`, `ENOTSUP`)
/// has no UUID; any other failure is the read's, named for the call.
#[cfg(any(target_os = "macos", test))]
fn apfs_uuid(
    fs_type: &str,
    local: bool,
    ask: impl FnOnce() -> io::Result<Option<[u8; 16]>>,
) -> io::Result<Option<[u8; 16]>> {
    if fs_type != "apfs" || !local {
        return Ok(None);
    }
    match ask() {
        Ok(uuid) => Ok(uuid),
        Err(error) => match error.raw_os_error() {
            Some(MAC_INVALID | MAC_NOT_SUPPORTED) => Ok(None),
            _ => Err(failed("fgetattrlist", error)),
        },
    }
}

/// The GUID of the volume a path names in its volume GUID form,
/// `\\?\Volume{<guid>}\` and whatever follows: that prefix as the system
/// writes it, both braces, a GUID of 32 hex digits in groups of 8, 4, 4, 4
/// and 12 with a hyphen between two groups, and the separator after the
/// closing brace. The GUID is answered in lowercase, as
/// [`RawDomain::Windows`] spells it. A path of any other form names no
/// volume's GUID.
#[cfg(any(windows, test))]
fn volume_path_guid(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\Volume{")?;
    let (guid, rest) = rest.split_once('}')?;
    if !rest.starts_with('\\') {
        return None;
    }
    let shaped = guid.len() == 36
        && guid.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        });
    shaped.then(|| guid.to_ascii_lowercase())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{failed, Opened, RawDomain};
    use rustix::fs::{fstat, fstatfs, fstatvfs, makedev, statx, AtFlags, Statx, StatxFlags};
    use rustix::io::Errno;
    use std::io;

    /// `STATX_SUBVOL`, which the pinned `rustix` passes through and does not
    /// name.
    const STATX_SUBVOL: u32 = 0x8000;

    /// A filesystem's magic number as its 32 bits, whatever the width and
    /// the sign of the platform's word for it: a word too wide to be one is
    /// no known filesystem's.
    fn magic(word: impl TryInto<i64>) -> i64 {
        word.try_into().map_or(0, |word| word & 0xFFFF_FFFF)
    }

    pub(super) fn read(handle: &impl Opened) -> io::Result<RawDomain> {
        let volume = fstatfs(handle).map_err(|errno| failed("fstatfs", errno.into()))?;
        // `rustix` keeps the two words of a `statfs` filesystem id to itself
        // and folds them into the one number its `statvfs` answers. Its
        // raw-syscall backend folds both words, the first low. Its libc
        // backend answers the C library's own fold, which keeps both words
        // under glibc and the first alone under musl. `rustix` takes the
        // raw-syscall backend on Linux for x86_64 and aarch64, the two this
        // crate is built for there, unless the build sets `rustix_use_libc`,
        // which no build of this repository does.
        let folded = fstatvfs(handle)
            .map_err(|errno| failed("fstatvfs", errno.into()))?
            .f_fsid;
        let asked = StatxFlags::BASIC_STATS
            | StatxFlags::MNT_ID
            | StatxFlags::from_bits_retain(STATX_SUBVOL);
        // An empty path with `AT_EMPTY_PATH` is the handle itself, which may
        // be an `O_PATH` one.
        let answered = statx(handle, "", AtFlags::EMPTY_PATH, asked);
        domain(magic(volume.f_type), folded, answered, || {
            fstat(handle).map(|stat| (stat.st_dev, stat.st_ino))
        })
    }

    /// The read of one handle from what the system answered for it: its
    /// filesystem's magic number, the filesystem id folded into one number
    /// with its first word low, and what `statx` said. A mount id and a
    /// subvolume id are in the read only where the returned mask holds
    /// their bits, and the inode is the entry's only where the mask holds
    /// its bit: the kernel fills a field it marks unanswered with a
    /// stand-in, which the read answers as zero, no inode. The device has
    /// no bit, since the kernel answers it always. Where the system has no
    /// `statx` at all, an old kernel or a filter that refuses the call, no
    /// mount id is answered and the entry's device and inode are the ones
    /// `numbered` reads; any other failure of `statx` is the read's
    /// failure.
    pub(super) fn domain(
        magic: i64,
        folded: u64,
        answered: rustix::io::Result<Statx>,
        numbered: impl FnOnce() -> rustix::io::Result<(u64, u64)>,
    ) -> io::Result<RawDomain> {
        let fsid = [folded as u32, (folded >> 32) as u32];
        match answered {
            Ok(entry) => {
                let returned = |bit: u32| entry.stx_mask & bit != 0;
                let ino = if returned(StatxFlags::INO.bits()) {
                    entry.stx_ino
                } else {
                    0
                };
                Ok(RawDomain::Linux {
                    magic,
                    fsid,
                    mount_id: returned(StatxFlags::MNT_ID.bits()).then_some(entry.stx_mnt_id),
                    subvol: returned(STATX_SUBVOL).then_some(entry.stx_subvol),
                    dev: makedev(entry.stx_dev_major, entry.stx_dev_minor),
                    ino,
                })
            }
            Err(Errno::NOSYS) => {
                let (dev, ino) = numbered().map_err(|errno| failed("fstat", errno.into()))?;
                Ok(RawDomain::Linux {
                    magic,
                    fsid,
                    mount_id: None,
                    subvol: None,
                    dev,
                    ino,
                })
            }
            Err(errno) => Err(failed("statx", errno.into())),
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{apfs_uuid, failed, Opened, RawDomain};
    use std::io;
    use std::os::fd::{AsRawFd as _, RawFd};

    // The codes `apfs_uuid` reads as a volume that does not answer are the
    // system's own.
    const _: () =
        assert!(super::MAC_INVALID == libc::EINVAL && super::MAC_NOT_SUPPORTED == libc::ENOTSUP);

    pub(super) fn read(handle: &impl Opened) -> io::Result<RawDomain> {
        let fd = handle.as_fd().as_raw_fd();
        // SAFETY: an all-zero `statfs` is a valid value of the plain-data
        // struct the call fills.
        let mut volume: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor stays open for the borrow of `handle`, and
        // `volume` is writable for the call.
        if unsafe { libc::fstatfs(fd, &mut volume) } != 0 {
            return Err(failed("fstatfs", io::Error::last_os_error()));
        }
        let entry = rustix::fs::fstat(handle).map_err(|errno| failed("fstat", errno.into()))?;
        let fs_type = String::from_utf8_lossy(&text(&volume.f_fstypename)).into_owned();
        let local = volume.f_flags & libc::MNT_LOCAL.cast_unsigned() != 0;
        let volume_uuid = apfs_uuid(&fs_type, local, || volume_uuid(fd))?;
        Ok(RawDomain::Mac {
            fs_type,
            local,
            // Widened as `std` widens a device for its metadata, so the two
            // spell one device alike.
            dev: entry.st_dev as u64,
            ino: entry.st_ino,
            volume_uuid,
        })
    }

    /// The bytes of a C string in a fixed field, up to its NUL.
    fn text(field: &[libc::c_char]) -> Vec<u8> {
        field
            .iter()
            .take_while(|unit| **unit != 0)
            .map(|unit| unit.to_ne_bytes()[0])
            .collect()
    }

    /// The UUID of the volume the descriptor `fd` is open on, asked of that
    /// descriptor itself, whatever entry of the volume it is open on. An
    /// answer shorter than the one asked for holds no UUID; a call the
    /// system refuses is its error, as the system gave it.
    fn volume_uuid(fd: RawFd) -> io::Result<Option<[u8; 16]>> {
        /// What the call writes for the one attribute asked for: a length,
        /// then the UUID. The length is the size the system needed or the
        /// buffer's, whichever is smaller, and for this request the system
        /// needs exactly this size: a smaller length is an answer that
        /// holds no UUID.
        #[repr(C)]
        struct Answer {
            length: u32,
            uuid: [u8; 16],
        }

        let mut asked = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: 0,
            volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let mut answer = Answer {
            length: 0,
            uuid: [0; 16],
        };
        let size = std::mem::size_of::<Answer>();
        // SAFETY: the descriptor stays open for the caller's borrow of its
        // handle, `asked` is a whole attribute list, and `answer` is
        // writable for `size` bytes, the size passed.
        let read = unsafe {
            libc::fgetattrlist(
                fd,
                std::ptr::from_mut(&mut asked).cast(),
                std::ptr::from_mut(&mut answer).cast(),
                size,
                0,
            )
        };
        if read != 0 {
            return Err(io::Error::last_os_error());
        }
        let whole = usize::try_from(answer.length) == Ok(size);
        Ok(whole.then_some(answer.uuid))
    }
}

#[cfg(windows)]
mod windows {
    use super::{failed, refused, volume_path_guid, Opened, RawDomain, Refused};
    use std::io;
    use std::os::windows::io::RawHandle;
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, ERROR_PATH_NOT_FOUND,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
        GetVolumeInformationByHandleW, FILE_ID_INFO, VOLUME_NAME_GUID,
    };

    // The codes `refused` tells apart are the system's own.
    const _: () = assert!(
        super::INVALID_FUNCTION.cast_unsigned() == ERROR_INVALID_FUNCTION
            && super::PATH_NOT_FOUND.cast_unsigned() == ERROR_PATH_NOT_FOUND
            && super::NOT_SUPPORTED.cast_unsigned() == ERROR_NOT_SUPPORTED
            && super::INVALID_PARAMETER.cast_unsigned() == ERROR_INVALID_PARAMETER
    );

    pub(super) fn read(handle: &impl Opened) -> io::Result<RawDomain> {
        let raw = handle.as_raw_handle();
        // A filesystem name is at most `MAX_PATH` units and its NUL.
        let mut name = [0u16; 261];
        let capacity = u32::try_from(name.len()).expect("the name buffer is 261 units");
        // SAFETY: the handle stays open for the borrow of `handle`; `name`
        // is writable for `capacity` units; a null pointer with a zero size
        // asks for none of the other answers.
        let read = unsafe {
            GetVolumeInformationByHandleW(
                raw,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                capacity,
            )
        };
        if read == 0 {
            return Err(failed(
                "GetVolumeInformationByHandleW",
                io::Error::last_os_error(),
            ));
        }
        let end = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(name.len());
        let fs_name = String::from_utf16_lossy(&name[..end]);

        // SAFETY: an all-zero `FILE_ID_INFO` is a valid value of the
        // plain-data struct the call fills.
        let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
        let size =
            u32::try_from(std::mem::size_of::<FILE_ID_INFO>()).expect("FILE_ID_INFO is 24 bytes");
        // SAFETY: the handle stays open for the borrow of `handle`, and
        // `info` is writable for `size` bytes, the size of the class asked
        // for.
        let read = unsafe {
            GetFileInformationByHandleEx(
                raw,
                FileIdInfo,
                std::ptr::from_mut(&mut info).cast(),
                size,
            )
        };
        if read == 0 {
            let error = io::Error::last_os_error();
            return match refused(error.raw_os_error()) {
                // A volume that answers no file id has nothing a record of
                // a move could name.
                Refused::Unanswered => Ok(RawDomain::Other),
                Refused::NoSuchPath | Refused::Failed => {
                    Err(failed("GetFileInformationByHandleEx(FileIdInfo)", error))
                }
            };
        }
        Ok(RawDomain::Windows {
            fs_name,
            volume_guid: volume_guid(raw)?,
            serial: info.VolumeSerialNumber,
            id: info.FileId.Identifier,
        })
    }

    /// The GUID of the volume `raw` is open on, from the handle's final path
    /// in its volume GUID form, `\\?\Volume{<guid>}\..`, which
    /// `volume_path_guid` reads. A volume that has no such path, and a path
    /// of another form, is no GUID; any other failure is the read's.
    fn volume_guid(raw: RawHandle) -> io::Result<Option<String>> {
        let mut path = vec![0u16; 512];
        let len = loop {
            let capacity = u32::try_from(path.len()).unwrap_or(u32::MAX);
            // SAFETY: the handle stays open for the caller's borrow of it,
            // and `path` holds `capacity` UTF-16 units.
            let len = unsafe {
                GetFinalPathNameByHandleW(raw, path.as_mut_ptr(), capacity, VOLUME_NAME_GUID)
            } as usize;
            if len == 0 {
                let error = io::Error::last_os_error();
                return match refused(error.raw_os_error()) {
                    // `ERROR_PATH_NOT_FOUND` is what a volume with no GUID
                    // path, a network share, is expected to answer; the
                    // exact code is to be confirmed on a real share.
                    Refused::Unanswered | Refused::NoSuchPath => Ok(None),
                    Refused::Failed => {
                        Err(failed("GetFinalPathNameByHandleW(VOLUME_NAME_GUID)", error))
                    }
                };
            }
            // Success answers the length without the NUL; a buffer too
            // small answers the size it needs, NUL included.
            if len < path.len() {
                break len;
            }
            path.resize(len.saturating_add(1), 0);
        };
        let text = String::from_utf16_lossy(&path[..len]);
        Ok(volume_path_guid(&text))
    }
}

#[cfg(test)]
#[path = "move_volume_tests.rs"]
mod tests;
