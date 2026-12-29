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
/// its two names at the time of that call.
#[derive(Debug)]
pub struct MoveClass {
    pub(crate) arm: MoveArm,
}

impl MoveClass {
    /// How the move is carried out.
    pub fn arm(&self) -> MoveArm {
        self.arm
    }
}

/// What one open handle says of where its entry lives: one read, as the
/// platform answers it, with no verdict in it. A value of any shape exists
/// on every platform, so that each platform's rules are judged on any host.
#[derive(Clone, Debug, PartialEq, Eq)]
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
        /// The inode of the entry.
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
        /// The volume's UUID, where its mount point answered one and is
        /// still this entry's device.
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
/// read asks the system about the handle, with no ioctl and no sync, and
/// looks at no name under the root; on macOS alone it asks one thing more,
/// of the directory the handle's volume is mounted on, named by its path:
/// the volume's UUID. An identity the system does not answer is absent from
/// the value; a call that fails otherwise is the error, named for the call.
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

/// Whether `other` lies in the domain of `root`, every identity that says so
/// answered on both sides: on Linux one mount id, one filesystem id that is
/// not zero, and one subvolume id or none on either; on macOS one device, on
/// local APFS; on Windows one volume GUID and one serial number. Two reads
/// of different platforms' shapes are never one domain, and a read with an
/// identity missing is in no domain, its own included.
pub(crate) fn same_domain(root: &RawDomain, other: &RawDomain) -> bool {
    match (root, other) {
        (
            RawDomain::Linux {
                fsid,
                mount_id,
                subvol,
                ..
            },
            RawDomain::Linux {
                fsid: other_fsid,
                mount_id: other_mount,
                subvol: other_subvol,
                ..
            },
        ) => {
            mount_id.is_some()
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
                ..
            },
            RawDomain::Mac {
                fs_type: other_type,
                local: other_local,
                dev: other_dev,
                ..
            },
        ) => {
            dev == other_dev && *local && *other_local && fs_type == "apfs" && other_type == "apfs"
        }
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
        ) => volume_guid.is_some() && volume_guid == other_guid && serial == other_serial,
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
/// inode that is not zero at every read, and on macOS the root's volume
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
    let mut numbered = || {
        reads.all(|read| {
            matches!(read, RawDomain::Linux { ino, .. } | RawDomain::Mac { ino, .. } if *ino != 0)
        })
    };
    match root {
        RawDomain::Linux { .. } => numbered(),
        RawDomain::Mac { volume_uuid, .. } => volume_uuid.is_some() && numbered(),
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
/// `root_number` the live root directory's number. Every recorded field
/// must be the live root's: the filesystem's name, the root's inode or file
/// id, the volume's filesystem id, UUID, or GUID and serial number, and the
/// subvolume, present on both sides or on neither. No device is compared.
pub(crate) fn root_matches(
    recorded: &RootFields,
    root: &RawDomain,
    root_number: &FileNumber,
) -> bool {
    RootFields::live(root, root_number).is_some_and(|live| live == *recorded)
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
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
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
    /// their bits. Where the system has no `statx` at all, an old kernel or
    /// a filter that refuses the call, no mount id is answered and the
    /// entry's device and inode are the ones `numbered` reads; any other
    /// failure of `statx` is the read's failure.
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
                Ok(RawDomain::Linux {
                    magic,
                    fsid,
                    mount_id: returned(StatxFlags::MNT_ID.bits()).then_some(entry.stx_mnt_id),
                    subvol: returned(STATX_SUBVOL).then_some(entry.stx_subvol),
                    dev: makedev(entry.stx_dev_major, entry.stx_dev_minor),
                    ino: entry.stx_ino,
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
    use super::{failed, Opened, RawDomain};
    use std::io;
    use std::os::fd::AsRawFd as _;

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
        let fs_type = text(&volume.f_fstypename);
        Ok(RawDomain::Mac {
            fs_type: String::from_utf8_lossy(&fs_type).into_owned(),
            local: volume.f_flags & libc::MNT_LOCAL.cast_unsigned() != 0,
            // Widened as `std` widens a device for its metadata, so the two
            // spell one device alike.
            dev: entry.st_dev as u64,
            ino: entry.st_ino,
            volume_uuid: volume_uuid(&volume.f_mntonname, entry.st_dev)?,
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

    /// The UUID of the volume whose device is `dev`, asked of the directory
    /// it is mounted on, `mount_point`: the system answers a volume's
    /// attributes for the volume's root directory alone. The mount point is
    /// named by its path with no link followed at its last component and is
    /// not opened, so it needs no permission of its own. The same call
    /// answers the device of what the path names, and the UUID is taken only
    /// where that is `dev`: another volume mounted there since is no UUID.
    /// A volume that does not answer the query (`EINVAL`, `ENOTSUP`) has no
    /// UUID; any other failure is the read's.
    fn volume_uuid(mount_point: &[libc::c_char], dev: libc::dev_t) -> io::Result<Option<[u8; 16]>> {
        /// What the call writes for the two attributes asked for: the length
        /// of the whole answer, the device, then the UUID.
        #[repr(C)]
        struct Answer {
            length: u32,
            dev: libc::dev_t,
            uuid: [u8; 16],
        }

        let Ok(path) = std::ffi::CString::new(text(mount_point)) else {
            return Ok(None);
        };
        let mut asked = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_DEVID,
            volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let mut answer = Answer {
            length: 0,
            dev: 0,
            uuid: [0; 16],
        };
        let size = std::mem::size_of::<Answer>();
        // SAFETY: `path` is a NUL-terminated string that outlives the call,
        // `asked` is a whole attribute list, and `answer` is writable for
        // `size` bytes, the size passed.
        let read = unsafe {
            libc::getattrlist(
                path.as_ptr(),
                std::ptr::from_mut(&mut asked).cast(),
                std::ptr::from_mut(&mut answer).cast(),
                size,
                libc::FSOPT_NOFOLLOW,
            )
        };
        if read != 0 {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::EINVAL | libc::ENOTSUP) => Ok(None),
                _ => {
                    let call = format!("getattrlist of the mount point {}", path.to_string_lossy());
                    Err(failed(&call, error))
                }
            };
        }
        let whole = usize::try_from(answer.length) == Ok(size);
        Ok((whole && answer.dev == dev).then_some(answer.uuid))
    }
}

#[cfg(windows)]
mod windows {
    use super::{failed, refused, Opened, RawDomain, Refused};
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
    /// in its volume GUID form, `\\?\Volume{<guid>}\..`. A volume that has
    /// no such path, and a path of another form, is no GUID; any other
    /// failure is the read's.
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
            path.resize(len, 0);
        };
        let text = String::from_utf16_lossy(&path[..len]);
        let guid = text
            .split_once("Volume{")
            .and_then(|(_, rest)| rest.split_once('}'))
            .map(|(guid, _)| guid.to_ascii_lowercase());
        Ok(guid)
    }
}

#[cfg(test)]
#[path = "move_volume_tests.rs"]
mod tests;
