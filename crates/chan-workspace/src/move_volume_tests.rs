use super::*;
use crate::error::ChanError;
use crate::library::Library;
use crate::move_hooks::{self, Point};
use crate::sidecar_store::stages::{self, Stage};
use crate::workspace::Workspace;
use std::path::Path;
use std::sync::Arc;

/// A registered workspace over a directory of its own that holds the file
/// `notes/a.md` and the folder `archive`.
struct Fixture {
    workspace: Arc<Workspace>,
    dir: tempfile::TempDir,
    _config: tempfile::TempDir,
}

impl Fixture {
    /// The root as the workspace knows it, the key of every feed and point.
    fn root(&self) -> &Path {
        self.workspace.root()
    }

    /// The root's directory, for what a test puts in the tree itself.
    fn disk(&self) -> &Path {
        self.dir.path()
    }
}

fn fixture() -> Fixture {
    let config = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(dir.path()).unwrap();
    let workspace = library.open_workspace(dir.path()).unwrap();
    std::fs::create_dir(dir.path().join("notes")).unwrap();
    std::fs::write(dir.path().join("notes/a.md"), "a\n").unwrap();
    std::fs::create_dir(dir.path().join("archive")).unwrap();
    Fixture {
        workspace,
        dir,
        _config: config,
    }
}

/// The fixture's one move, and every path it reads: the root, the source's
/// folder, the source, and the destination's folder.
const FROM: &str = "notes/a.md";
const TO: &str = "archive/a.md";
const MOVE: [&str; 4] = ["", "notes", "notes/a.md", "archive"];

/// A move two folders deep, both names under one folder, and its reads.
const DEEP_FROM: &str = "shared/notes/a.md";
const DEEP_TO: &str = "shared/archive/a.md";
const DEEP: [&str; 5] = [
    "",
    "shared",
    "shared/notes",
    "shared/notes/a.md",
    "shared/archive",
];

fn deepen(f: &Fixture) {
    std::fs::create_dir_all(f.disk().join("shared/notes")).unwrap();
    std::fs::write(f.disk().join(DEEP_FROM), "a\n").unwrap();
    std::fs::create_dir(f.disk().join("shared/archive")).unwrap();
}

const UUID: [u8; 16] = [
    0x3f, 0x25, 0x04, 0xe0, 0x4f, 0x89, 0x11, 0xd3, 0x9a, 0x0c, 0x03, 0x05, 0xe8, 0x2c, 0x33, 0x01,
];
const GUID: &str = "8e1d7f2a-3b4c-4d5e-9f60-718293a4b5c6";
const OTHER_GUID: &str = "0f1e2d3c-4b5a-4978-8695-a4b3c2d1e0ff";

/// A Linux volume of the filesystem with the magic number `magic`, every
/// identity answered but the subvolume, which is `subvol`.
fn linux(magic: i64, subvol: Option<u64>) -> RawDomain {
    RawDomain::Linux {
        magic,
        fsid: [0x5eed_0001, 0x0bad_cafe],
        mount_id: Some(41),
        subvol,
        dev: 2049,
        ino: 2,
    }
}

fn ext4() -> RawDomain {
    linux(0xEF53, None)
}

fn btrfs() -> RawDomain {
    linux(0x9123_683E, Some(256))
}

fn mac(fs_type: &str, local: bool) -> RawDomain {
    RawDomain::Mac {
        fs_type: fs_type.to_string(),
        local,
        dev: 16_777_234,
        ino: 2,
        volume_uuid: Some(UUID),
    }
}

fn windows(fs_name: &str) -> RawDomain {
    RawDomain::Windows {
        fs_name: fs_name.to_string(),
        volume_guid: Some(GUID.to_string()),
        serial: 2_882_400_001,
        id: [0; 16],
    }
}

/// What `volume` reads for one of its entries: the same volume, and the
/// entry's own inode or file id.
fn entry(volume: &RawDomain, number: u64) -> RawDomain {
    let mut read = volume.clone();
    match &mut read {
        RawDomain::Linux { ino, .. } | RawDomain::Mac { ino, .. } => *ino = 100 + number,
        RawDomain::Windows { id, .. } => id[..8].copy_from_slice(&(100 + number).to_le_bytes()),
        RawDomain::Other => {}
    }
    read
}

type Reads = Vec<(&'static str, RawDomain)>;

/// The reads of a move that lies whole on `volume`: one for each of `rels`.
fn reads(volume: &RawDomain, rels: &[&'static str]) -> Reads {
    rels.iter()
        .zip(1..)
        .map(|(rel, number)| (*rel, entry(volume, number)))
        .collect()
}

/// `reads` with the read of `rel` changed.
fn but(mut reads: Reads, rel: &str, change: impl Fn(&mut RawDomain)) -> Reads {
    let read = reads
        .iter_mut()
        .find(|(at, _)| *at == rel)
        .unwrap_or_else(|| panic!("no read of {rel:?} to change"));
    change(&mut read.1);
    reads
}

/// `reads` with every read changed.
fn every(mut reads: Reads, change: impl Fn(&mut RawDomain)) -> Reads {
    for (_, read) in &mut reads {
        change(read);
    }
    reads
}

/// `reads` with every read but the root's changed.
fn below(mut reads: Reads, change: impl Fn(&mut RawDomain)) -> Reads {
    for (rel, read) in &mut reads {
        if !rel.is_empty() {
            change(read);
        }
    }
    reads
}

fn mount(to: Option<u64>) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Linux { mount_id, .. } => *mount_id = to,
        other => panic!("{other:?} has no mount id"),
    }
}

/// Another mount: its own mount id and its own filesystem id.
fn mounted(id: u64) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Linux { mount_id, fsid, .. } => {
            *mount_id = Some(id);
            fsid[0] ^= u32::try_from(id).unwrap();
        }
        other => panic!("{other:?} has no mount id"),
    }
}

fn subvol(to: Option<u64>) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Linux { subvol, .. } => *subvol = to,
        other => panic!("{other:?} has no subvolume id"),
    }
}

fn fsid(to: [u32; 2]) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Linux { fsid, .. } => *fsid = to,
        other => panic!("{other:?} has no filesystem id"),
    }
}

fn inode(to: u64) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Linux { ino, .. } | RawDomain::Mac { ino, .. } => *ino = to,
        other => panic!("{other:?} has no inode"),
    }
}

fn uuid(to: Option<[u8; 16]>) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Mac { volume_uuid, .. } => *volume_uuid = to,
        other => panic!("{other:?} has no volume UUID"),
    }
}

fn guid(to: Option<&'static str>) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Windows { volume_guid, .. } => *volume_guid = to.map(str::to_string),
        other => panic!("{other:?} has no volume GUID"),
    }
}

fn device(to: u64) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Linux { dev, .. } | RawDomain::Mac { dev, .. } => *dev = to,
        other => panic!("{other:?} has no device of this kind"),
    }
}

fn serial(to: u64) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Windows { serial, .. } => *serial = to,
        other => panic!("{other:?} has no serial number"),
    }
}

fn file_id(to: [u8; 16]) -> impl Fn(&mut RawDomain) {
    move |read| match read {
        RawDomain::Windows { id, .. } => *id = to,
        other => panic!("{other:?} has no file id"),
    }
}

type Arm = std::result::Result<MoveArm, ChanError>;

fn classify(f: &Fixture, from: &str, to: &str) -> Arm {
    MoveClass::classify(&f.workspace, from, to).map(|class| class.arm())
}

fn feed(f: &Fixture, fed: &[(&'static str, RawDomain)]) -> Vec<move_hooks::Fed> {
    fed.iter()
        .map(|(rel, domain)| move_hooks::feed_domain(f.root(), rel, domain.clone()))
        .collect()
}

/// The paths whose domain was read under the fixture's root, in sequence.
fn domain_reads(log: &move_hooks::Log) -> Vec<String> {
    log.entries()
        .into_iter()
        .filter(|(point, _)| *point == Point::DomainRead)
        .map(|(_, item)| item)
        .collect()
}

/// Classify a move with `fed` standing in for the reads of its paths. Every
/// read the classifier makes must be one of them, so that what it judges is
/// the fed volume and never the one the test happens to run on.
#[track_caller]
fn classify_fed(f: &Fixture, fed: &[(&'static str, RawDomain)], from: &str, to: &str) -> Arm {
    let _fed = feed(f, fed);
    let log = move_hooks::log(&[f.root()]);
    let found = classify(f, from, to);
    for read in domain_reads(&log) {
        assert!(
            fed.iter().any(|(rel, _)| *rel == read),
            "the read of {read:?} was not fed (moving {from} to {to})"
        );
    }
    found
}

#[track_caller]
fn assert_arm(found: &Arm, expected: MoveArm, arm: &str) {
    assert!(
        matches!(found, Ok(class) if *class == expected),
        "{arm}: classified {found:?}, expected {expected:?}"
    );
}

/// The refusal of a move between two volumes: the error a rename across
/// devices answers, naming both paths.
#[track_caller]
fn assert_cross_device(found: &Arm, from: &str, to: &str, arm: &str) {
    assert!(
        matches!(found, Err(ChanError::Io(message))
            if message.contains("different volumes") && message.contains(from) && message.contains(to)),
        "{arm}: classified {found:?}, expected the cross-device refusal of {from} to {to}"
    );
}

#[test]
fn only_btrfs_ext4_apfs_and_ntfs_classify_stable() {
    let f = fixture();
    let stable = [
        ("ext4", ext4()),
        ("btrfs", btrfs()),
        ("local apfs", mac("apfs", true)),
        ("ntfs", windows("NTFS")),
    ];
    for (name, volume) in &stable {
        let found = classify_fed(&f, &reads(volume, &MOVE), FROM, TO);
        assert_arm(&found, MoveArm::Stable, name);
    }
    let fallback = [
        ("xfs", linux(0x5846_5342, None)),
        ("tmpfs", linux(0x0102_1994, None)),
        ("overlay", linux(0x794C_7630, None)),
        ("fuse", linux(0x6573_5546, None)),
        ("nfs", linux(0x6969, None)),
        ("cifs", linux(0xFF53_4D42, None)),
        ("zfs", linux(0x2FC1_2FC1, None)),
        ("vfat", linux(0x4D44, None)),
        ("exfat", linux(0x2011_BAB0, None)),
        ("apfs that is not local", mac("apfs", false)),
        ("hfs", mac("hfs", true)),
        ("ReFS", windows("ReFS")),
        ("FAT32", windows("FAT32")),
        ("a platform whose volumes are not read", RawDomain::Other),
    ];
    for (name, volume) in &fallback {
        let found = classify_fed(&f, &reads(volume, &MOVE), FROM, TO);
        assert_arm(&found, MoveArm::Fallback, name);
    }

    // The volume the fixture is really on, nothing fed and nothing forced:
    // what the read says of it is checked against a stat and a `statfs` of
    // the root's path, and only ext4 and btrfs are stable.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;

        fn wide(word: impl TryInto<i64>) -> i64 {
            match word.try_into() {
                Ok(word) => word & 0xFFFF_FFFF,
                Err(_) => panic!("a filesystem's magic number fits 64 bits"),
            }
        }

        let magic = wide(rustix::fs::statfs(f.disk()).unwrap().f_type);
        let meta = std::fs::metadata(f.disk()).unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(f.disk(), cap_std::ambient_authority()).unwrap();
        let read = read_domain(&dir).unwrap();
        let RawDomain::Linux {
            magic: read_magic,
            fsid,
            mount_id,
            dev,
            ino,
            ..
        } = read.clone()
        else {
            panic!("a Linux host read {read:?}");
        };
        assert_eq!(
            (read_magic, dev, ino),
            (magic, meta.dev(), meta.ino()),
            "the root's magic number, device and inode, read from its handle and from its path"
        );
        let folded = rustix::fs::statvfs(f.disk()).unwrap().f_fsid;
        assert_eq!(
            u64::from(fsid[0]) | (u64::from(fsid[1]) << 32),
            folded,
            "the root's filesystem id, its first word low, and the path's"
        );
        // The same two words as the C library's `fstatfs` of that handle
        // holds them, taken by their position in its `fsid_t`.
        let words: [u32; 2] = {
            use std::os::fd::AsRawFd as _;
            // SAFETY: an all-zero `statfs` is a valid value of the
            // plain-data struct the call fills.
            let mut raw: libc::statfs = unsafe { std::mem::zeroed() };
            // SAFETY: the descriptor stays open for the borrow of `dir`,
            // and `raw` is writable for the call.
            let read = unsafe { libc::fstatfs(dir.as_raw_fd(), &mut raw) };
            assert_eq!(read, 0, "fstatfs: {}", std::io::Error::last_os_error());
            // SAFETY: `fsid_t` is two C ints and nothing else, which the
            // transmute checks by size; any bits are a valid `[u32; 2]`.
            unsafe { std::mem::transmute::<libc::fsid_t, [u32; 2]>(raw.f_fsid) }
        };
        assert_eq!(
            fsid, words,
            "the root's filesystem id, word for word as the system call answers it"
        );
        // The mount that holds the root, as the kernel lists it: the last
        // listed of the mounts whose mount point is the longest one above
        // the root.
        let canon = std::fs::canonicalize(f.disk()).unwrap();
        let listed = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        let holding = listed
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let id: u64 = fields.next()?.parse().ok()?;
                let point = fields.nth(3)?;
                canon
                    .starts_with(point)
                    .then_some((Path::new(point).components().count(), id))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, id)| id);
        assert!(holding.is_some(), "no mount is listed above {canon:?}");
        assert_eq!(
            mount_id, holding,
            "the root's mount id, read from its handle and listed for its path"
        );
        let named = magic == 0xEF53 || magic == 0x9123_683E;
        let answered = mount_id.is_some() && fsid != [0, 0];
        let expected = if named && answered {
            MoveArm::Stable
        } else {
            MoveArm::Fallback
        };
        let found = classify(&f, FROM, TO);
        assert_arm(
            &found,
            expected,
            &format!("the fixture's own volume, magic {magic:#x}"),
        );
    }
}

#[test]
fn mixed_subvol_masks_or_changed_mount_ids_give_no_stable_witness() {
    let f = fixture();
    deepen(&f);

    // Each tree is stable when every read agrees.
    let found = classify_fed(&f, &reads(&btrfs(), &MOVE), FROM, TO);
    assert_arm(
        &found,
        MoveArm::Stable,
        "btrfs, a subvolume id at every read",
    );
    let found = classify_fed(&f, &reads(&ext4(), &DEEP), DEEP_FROM, DEEP_TO);
    assert_arm(&found, MoveArm::Stable, "ext4, two folders deep");

    let without = linux(0x9123_683E, None);
    let arms: Vec<(&str, Reads)> = vec![
        (
            "a subvolume id at the root and none at the source's folder",
            but(reads(&btrfs(), &MOVE), "notes", subvol(None)),
        ),
        (
            "a subvolume id at the root and none at the source",
            but(reads(&btrfs(), &MOVE), "notes/a.md", subvol(None)),
        ),
        (
            "a subvolume id at the root and none at the destination's folder",
            but(reads(&btrfs(), &MOVE), "archive", subvol(None)),
        ),
        (
            "no subvolume id at the root and one at the source's folder",
            but(reads(&without, &MOVE), "notes", subvol(Some(256))),
        ),
        (
            "no subvolume id at the root and one everywhere below it",
            but(reads(&btrfs(), &MOVE), "", subvol(None)),
        ),
        (
            "no mount id at any read",
            every(reads(&ext4(), &MOVE), mount(None)),
        ),
        (
            "no mount id at the root",
            but(reads(&ext4(), &MOVE), "", mount(None)),
        ),
        (
            "no mount id at the source",
            but(reads(&ext4(), &MOVE), "notes/a.md", mount(None)),
        ),
        (
            "a filesystem id of zero at every read",
            every(reads(&ext4(), &MOVE), fsid([0, 0])),
        ),
        (
            "an inode of zero at the source's folder",
            but(reads(&ext4(), &MOVE), "notes", inode(0)),
        ),
        (
            "an inode of zero at the root",
            but(reads(&ext4(), &MOVE), "", inode(0)),
        ),
        (
            "no volume UUID at the root on apfs",
            but(reads(&mac("apfs", true), &MOVE), "", uuid(None)),
        ),
        (
            "an inode of zero at the source's folder on apfs",
            but(reads(&mac("apfs", true), &MOVE), "notes", inode(0)),
        ),
        (
            "an inode of zero at the root on apfs",
            but(reads(&mac("apfs", true), &MOVE), "", inode(0)),
        ),
        (
            "no volume GUID at any read on ntfs",
            every(reads(&windows("NTFS"), &MOVE), guid(None)),
        ),
        // One identity differs at a folder on the way, and both ends of the
        // move read as the root's.
        (
            "another filesystem id at the source's folder",
            but(reads(&ext4(), &MOVE), "notes", fsid([7, 7])),
        ),
        (
            "another subvolume id at the source's folder",
            but(reads(&btrfs(), &MOVE), "notes", subvol(Some(257))),
        ),
        (
            "another device at the source's folder on apfs",
            but(
                reads(&mac("apfs", true), &MOVE),
                "notes",
                device(16_777_235),
            ),
        ),
        (
            "another volume GUID at the source's folder on ntfs",
            but(
                reads(&windows("NTFS"), &MOVE),
                "notes",
                guid(Some(OTHER_GUID)),
            ),
        ),
        (
            "another serial number at the source's folder on ntfs",
            but(reads(&windows("NTFS"), &MOVE), "notes", serial(7)),
        ),
        // An end of the move with an identity missing: whether the two ends
        // are one domain cannot be said, so the move is not refused.
        (
            "a filesystem id of zero at the source",
            but(reads(&ext4(), &MOVE), FROM, fsid([0, 0])),
        ),
        (
            "a filesystem id of zero at the destination's folder",
            but(reads(&ext4(), &MOVE), "archive", fsid([0, 0])),
        ),
        (
            "no volume GUID at the source on ntfs",
            but(reads(&windows("NTFS"), &MOVE), FROM, guid(None)),
        ),
        (
            "no volume GUID at the destination's folder on ntfs",
            but(reads(&windows("NTFS"), &MOVE), "archive", guid(None)),
        ),
        (
            "an end that is not read at all",
            but(reads(&ext4(), &MOVE), "archive", |read| {
                *read = RawDomain::Other
            }),
        ),
    ];
    for (name, fed) in &arms {
        let found = classify_fed(&f, fed, FROM, TO);
        assert_arm(&found, MoveArm::Fallback, name);
    }

    // Only the root must answer a volume UUID.
    let fed = every(reads(&mac("apfs", true), &MOVE), uuid(None));
    let fed = but(fed, "", uuid(Some(UUID)));
    let found = classify_fed(&f, &fed, FROM, TO);
    assert_arm(
        &found,
        MoveArm::Stable,
        "a volume UUID at the root and at no other read",
    );

    // A folder both names lie under, in another domain than the root while
    // everything below it reads as the root's: no end of the move left the
    // root's domain, and the way to both did.
    let deep: Vec<(&str, Reads)> = vec![
        (
            "another mount id at a folder above both names",
            but(reads(&ext4(), &DEEP), "shared", mount(Some(42))),
        ),
        (
            "no mount id at a folder above both names",
            but(reads(&ext4(), &DEEP), "shared", mount(None)),
        ),
        (
            "another subvolume id at a folder above both names",
            but(reads(&btrfs(), &DEEP), "shared", subvol(Some(257))),
        ),
        (
            "both names behind one mount below the root",
            below(reads(&ext4(), &DEEP), mounted(42)),
        ),
    ];
    for (name, fed) in &deep {
        let found = classify_fed(&f, fed, DEEP_FROM, DEEP_TO);
        assert_arm(&found, MoveArm::Fallback, name);
    }
}

#[test]
fn a_mac_volume_can_share_a_domain_without_supporting_move_records() {
    for (fs_type, local, volume_uuid) in [
        ("hfs", true, None),
        ("hfs", true, Some(UUID)),
        ("smbfs", false, None),
        ("apfs", false, None),
    ] {
        let mut root = mac(fs_type, local);
        uuid(volume_uuid)(&mut root);
        let mut child = entry(&root, 1);
        assert!(same_domain(&root, &child), "{root:?}");
        assert_eq!(
            classify_walks(&root, std::slice::from_ref(&child), &[]),
            Classified::Fallback,
            "{root:?}"
        );
        device(16_777_235)(&mut child);
        assert!(!same_domain(&root, &child), "{root:?}");
        assert_eq!(
            classify_walks(&root, &[child], &[]),
            Classified::CrossDevice,
            "{root:?}"
        );
    }

    let hfs = mac("hfs", true);
    assert!(!same_domain(&hfs, &mac("apfs", true)));
    assert!(!same_domain(&hfs, &mac("hfs", false)));
    let unnamed = mac("", true);
    assert!(!same_domain(&unnamed, &unnamed));
    let mut child = entry(&hfs, 1);
    uuid(Some([0x22; 16]))(&mut child);
    assert!(!same_domain(&hfs, &child));
    uuid(None)(&mut child);
    assert!(!same_domain(&hfs, &child));
    assert!(!same_domain(&child, &hfs));
}

#[test]
fn an_apfs_entry_may_omit_the_volume_uuid_but_cannot_contradict_the_root() {
    let root = mac("apfs", true);
    let mut child = entry(&root, 1);
    uuid(Some([0x22; 16]))(&mut child);
    assert!(!same_domain(&root, &child));
    uuid(None)(&mut child);
    assert!(same_domain(&root, &child));
    assert!(!same_domain(&child, &root));
    assert!(!same_domain(&child, &child));
}

#[test]
fn a_linux_domain_requires_matching_device_and_magic() {
    let root = ext4();
    let mut child = entry(&root, 1);
    device(2050)(&mut child);
    let other_magic = linux(0x9123_683E, None);
    assert_eq!(
        [same_domain(&root, &child), same_domain(&root, &other_magic)],
        [false, false]
    );
}

#[test]
fn a_windows_volume_guid_and_serial_cannot_override_the_filesystem_name() {
    assert!(!same_domain(&windows("NTFS"), &windows("ReFS")));
}

#[test]
fn refs_ids_take_the_flush_fallback_whatever_their_halves() {
    let f = fixture();
    let root_id: [u8; 16] = [0x11; 16];
    let mut low = root_id;
    low[..8].copy_from_slice(&[0x22; 8]);
    let mut high = root_id;
    high[8..].copy_from_slice(&[0x22; 8]);
    let arms = [
        ("every file id equal", root_id),
        ("file ids that differ in their low half", low),
        ("file ids that differ in their high half", high),
    ];
    for (name, below) in arms {
        // The root has one id and every read below it the arm's.
        let on = |fs_name: &str| {
            let fed = every(reads(&windows(fs_name), &MOVE), file_id(below));
            but(fed, "", file_id(root_id))
        };
        let found = classify_fed(&f, &on("ReFS"), FROM, TO);
        assert_arm(&found, MoveArm::Fallback, &format!("ReFS, {name}"));
        // The ids decide nothing: the same reads on NTFS are stable.
        let found = classify_fed(&f, &on("NTFS"), FROM, TO);
        assert_arm(&found, MoveArm::Stable, &format!("NTFS, {name}"));
    }
}

#[test]
fn a_path_through_a_link_takes_the_fallback_arm() {
    let f = fixture();
    let fed = reads(&ext4(), &MOVE);

    // A link, in the root and to a folder in it, on the way to the source
    // and on the way to the destination. A file of the source's name lies
    // where a walk that passed over the link's name would look for it, and
    // everything behind the link is fed the root's own volume: only the
    // link can be why the move is not stable.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("notes", f.disk().join("link")).unwrap();
        std::fs::write(f.disk().join("a.md"), "another file\n").unwrap();
        std::os::unix::fs::symlink("notes/a.md", f.disk().join("alias.md")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(f.disk().join("pipe"))
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo: {made}");

        let mut fed = fed.clone();
        for (rel, number) in ["link", "link/a.md", "alias.md", "pipe"]
            .into_iter()
            .zip(10..)
        {
            fed.push((rel, entry(&ext4(), number)));
        }
        let _fed = feed(&f, &fed);
        let arms = [
            ("a source whose folder is a link", "link/a.md", TO),
            ("a destination whose folder is a link", FROM, "link/b.md"),
            ("a source that is a link", "alias.md", "archive/alias.md"),
            ("a source that is a FIFO", "pipe", "archive/pipe"),
        ];
        for forced in [false, true] {
            let _forced = forced.then(|| move_hooks::force_class(f.root(), None, MoveArm::Stable));
            for (name, from, to) in arms {
                let log = move_hooks::log(&[f.root()]);
                let found = classify(&f, from, to);
                assert_arm(
                    &found,
                    MoveArm::Fallback,
                    &format!("{name} (stable forced: {forced})"),
                );
                let read = domain_reads(&log);
                assert_eq!(
                    read.first().map(String::as_str),
                    Some(""),
                    "{name}: the root is read first"
                );
                let behind: Vec<&String> = read
                    .iter()
                    .filter(|rel| {
                        ["link", "link/a.md", "link/b.md", "alias.md", "pipe"]
                            .contains(&rel.as_str())
                    })
                    .collect();
                assert!(
                    behind.is_empty(),
                    "{name}: nothing is read at or behind the link or the special file, and \
                     {behind:?} was (every read: {read:?})"
                );
            }
        }
    }

    // A source whose name holds nothing, and one whose folder does not
    // exist, are the missing-source error, a stable class forced or not.
    let _fed = feed(&f, &fed);
    for forced in [false, true] {
        let _forced = forced.then(|| move_hooks::force_class(f.root(), None, MoveArm::Stable));
        for from in ["notes/missing.md", "gone/a.md", "missing.md"] {
            let found = classify(&f, from, TO);
            assert!(
                matches!(&found, Err(ChanError::NotFound(message)) if message.contains(from)),
                "a source with nothing at {from} (stable forced: {forced}): {found:?}"
            );
        }
    }
    // A walk or an open the system refuses is the error, and names the
    // step and the root-relative path it failed at: here a name longer than
    // any filesystem takes, as a folder of the source, as the source, and
    // as a folder of the destination.
    #[cfg(unix)]
    {
        let long = "n".repeat(300);
        let arms = [
            (
                format!("{long}/a.md"),
                TO.to_string(),
                "looking at the folder",
                long.clone(),
            ),
            (
                format!("notes/{long}"),
                TO.to_string(),
                "opening the source",
                format!("notes/{long}"),
            ),
            (
                FROM.to_string(),
                format!("archive/{long}/a.md"),
                "looking at the folder",
                format!("archive/{long}"),
            ),
        ];
        for (from, to, step, at) in &arms {
            let found = classify(&f, from, to);
            let named = format!("{step} {at}");
            assert!(
                matches!(&found, Err(ChanError::Io(message)) if message.contains(&named)),
                "a refused step is an error that says {step:?} and where: {found:?}"
            );
        }
    }
    // A destination whose folders do not exist yet is classified by the
    // folders that do.
    let found = classify(&f, FROM, "archive/2026/q4/a.md");
    assert_arm(
        &found,
        MoveArm::Stable,
        "a destination two missing folders deep",
    );
}

#[test]
fn a_source_file_on_a_mount_of_its_own_is_classified_by_its_own_domain() {
    let f = fixture();
    deepen(&f);

    // The source's folders are the root's volume and the file itself is a
    // mount of its own.
    let bound = but(reads(&ext4(), &MOVE), FROM, mounted(77));
    let found = classify_fed(&f, &bound, FROM, TO);
    assert_cross_device(&found, FROM, TO, "a source file that is a mount of its own");
    {
        let _forced = move_hooks::force_class(f.root(), None, MoveArm::Stable);
        let found = classify_fed(&f, &bound, FROM, TO);
        assert_cross_device(&found, FROM, TO, "the same, a stable class forced");
    }
    // Two subvolumes of one mount are not two mounts: a folder that is a
    // subvolume of its own, moved inside the mount that holds it, has its
    // own subvolume id and filesystem id and the root's mount id, and
    // whether it moves is the rename's to say.
    let nested = |read: &mut RawDomain| {
        subvol(Some(257))(read);
        fsid([0x5eed_0101, 0x0bad_cafe])(read);
    };
    let moved = ["", "shared", "shared/notes", "shared/archive"];
    let fed = but(reads(&btrfs(), &moved), "shared/notes", nested);
    let found = classify_fed(&f, &fed, "shared/notes", "shared/archive/notes");
    assert_arm(
        &found,
        MoveArm::Fallback,
        "a source folder that is a subvolume of its own under the root's mount",
    );
    let fed = but(reads(&btrfs(), &DEEP), "shared/archive", nested);
    let found = classify_fed(&f, &fed, DEEP_FROM, DEEP_TO);
    assert_arm(
        &found,
        MoveArm::Fallback,
        "a destination folder that is a subvolume of its own under the root's mount",
    );
    // A mount id that differs is two mounts, every other identity the same.
    let fed = but(reads(&btrfs(), &MOVE), "archive", mount(Some(42)));
    let found = classify_fed(&f, &fed, FROM, TO);
    assert_cross_device(
        &found,
        FROM,
        TO,
        "another mount id at the destination's folder",
    );

    // The same file read as the root's volume.
    let found = classify_fed(&f, &reads(&ext4(), &MOVE), FROM, TO);
    assert_arm(
        &found,
        MoveArm::Stable,
        "the source file on the root's volume",
    );

    // A failed read of the source is the error of the classification, and
    // names what was being read, a stable class forced or not; the read
    // after it is made as any other.
    for forced in [false, true] {
        let _fed = feed(&f, &reads(&ext4(), &MOVE));
        let _forced = forced.then(|| move_hooks::force_class(f.root(), None, MoveArm::Stable));
        let _failing = move_hooks::fail_at(f.root(), FROM, Point::DomainRead, 1);
        let found = classify(&f, FROM, TO);
        assert!(
            matches!(&found, Err(ChanError::Io(message))
                if message.contains("reading the volume that holds notes/a.md")
                    && message.contains("DomainRead")),
            "a failed read of the source's volume (stable forced: {forced}): {found:?}"
        );
        let found = classify(&f, FROM, TO);
        assert_arm(&found, MoveArm::Stable, "the read failed once and no more");
    }

    // One end in the root's domain and one outside it, and two ends behind
    // two mounts, are refused; the ends alone decide it.
    let arms: Vec<(&str, Reads)> = vec![
        (
            "a destination folder that is another mount",
            but(reads(&ext4(), &DEEP), "shared/archive", mounted(42)),
        ),
        (
            "a source folder that is another mount, the file in it",
            but(
                but(reads(&ext4(), &DEEP), "shared/notes", mounted(42)),
                DEEP_FROM,
                mounted(42),
            ),
        ),
        (
            "the two names behind two mounts",
            but(
                but(
                    but(reads(&ext4(), &DEEP), "shared/notes", mounted(42)),
                    DEEP_FROM,
                    mounted(42),
                ),
                "shared/archive",
                mounted(43),
            ),
        ),
    ];
    for (name, fed) in &arms {
        let found = classify_fed(&f, fed, DEEP_FROM, DEEP_TO);
        assert_cross_device(&found, DEEP_FROM, DEEP_TO, name);
    }
    // The same refusal in the other two shapes of a read.
    let arms: Vec<(&str, Reads)> = vec![
        (
            "a destination folder on another device, on apfs",
            but(
                reads(&mac("apfs", true), &MOVE),
                "archive",
                device(16_777_235),
            ),
        ),
        (
            "a source on another device, on a filesystem that is not apfs",
            but(reads(&mac("hfs", true), &MOVE), FROM, device(16_777_235)),
        ),
        (
            "a destination folder on another volume, on ntfs",
            but(
                reads(&windows("NTFS"), &MOVE),
                "archive",
                guid(Some(OTHER_GUID)),
            ),
        ),
        (
            "a source with another serial number, on ntfs",
            but(reads(&windows("NTFS"), &MOVE), FROM, serial(7)),
        ),
        (
            "a source with another serial number, the destination's GUID unanswered",
            but(
                but(reads(&windows("NTFS"), &MOVE), FROM, serial(7)),
                "archive",
                guid(None),
            ),
        ),
    ];
    for (name, fed) in &arms {
        let found = classify_fed(&f, fed, FROM, TO);
        assert_cross_device(&found, FROM, TO, name);
    }
}

#[test]
fn move_hooks_act_for_their_own_root_and_end_with_their_guards() {
    let f = fixture();
    let other = fixture();
    let tmpfs = linux(0x0102_1994, None);

    // The points of one classification, in the sequence of its reads, are
    // seen under its own root and under no other.
    {
        let _fed = feed(&f, &reads(&ext4(), &MOVE));
        let log = move_hooks::log(&[f.root()]);
        let elsewhere = move_hooks::log(&[other.root()]);
        assert_arm(&classify(&f, FROM, TO), MoveArm::Stable, "ext4, fed");
        assert_eq!(
            log.entries(),
            MOVE.map(|rel| (Point::DomainRead, rel.to_string()))
                .to_vec(),
            "the reads of one classification"
        );
        assert_eq!(elsewhere.entries(), vec![], "another root's log");
    }

    // A forced class answers for the classifier until its guard drops, for
    // the one source it names or for every source.
    {
        let _fed = feed(&f, &reads(&tmpfs, &MOVE));
        let _beside = feed(&f, &[("notes/b.md", entry(&tmpfs, 9))]);
        std::fs::write(f.disk().join("notes/b.md"), "b\n").unwrap();
        assert_arm(&classify(&f, FROM, TO), MoveArm::Fallback, "tmpfs, fed");
        {
            let _forced = move_hooks::force_class(f.root(), None, MoveArm::Stable);
            assert_arm(
                &classify(&f, FROM, TO),
                MoveArm::Stable,
                "every move forced",
            );
            let found = classify(&f, "notes/b.md", "archive/b.md");
            assert_arm(&found, MoveArm::Stable, "every move forced, another source");
        }
        assert_arm(
            &classify(&f, FROM, TO),
            MoveArm::Fallback,
            "the force ended",
        );
        {
            let _forced = move_hooks::force_class(f.root(), Some(FROM), MoveArm::Stable);
            assert_arm(
                &classify(&f, FROM, TO),
                MoveArm::Stable,
                "one source forced",
            );
            let found = classify(&f, "notes/b.md", "archive/b.md");
            assert_arm(
                &found,
                MoveArm::Fallback,
                "one source forced, another source",
            );
        }
        let _forced = move_hooks::force_class(other.root(), None, MoveArm::Stable);
        assert_arm(
            &classify(&f, FROM, TO),
            MoveArm::Fallback,
            "another root forced",
        );
    }
    {
        let _fed = feed(&f, &reads(&ext4(), &MOVE));
        let _forced = move_hooks::force_class(f.root(), None, MoveArm::Fallback);
        assert_arm(
            &classify(&f, FROM, TO),
            MoveArm::Fallback,
            "the fallback forced on ext4",
        );
    }

    // The newest feed of a path decides its read, and a feed ends with its
    // guard.
    {
        let _fed = feed(&f, &reads(&ext4(), &DEEP));
        deepen(&f);
        let newer = move_hooks::feed_domain(f.root(), "shared", {
            let mut read = entry(&ext4(), 2);
            mount(Some(42))(&mut read);
            read
        });
        let found = classify(&f, DEEP_FROM, DEEP_TO);
        assert_arm(&found, MoveArm::Fallback, "a newer feed of one folder");
        drop(newer);
        let found = classify(&f, DEEP_FROM, DEEP_TO);
        assert_arm(&found, MoveArm::Stable, "the newer feed ended");
    }

    // While a stable class is forced under a root, a read there of a
    // filesystem no record names answers one a record names, with nothing
    // else of the read changed; a named one, a fed one and a read under
    // another root are answered as they are.
    let unnamed = [
        (tmpfs.clone(), linux(0xEF53, None)),
        (mac("hfs", false), mac("apfs", true)),
        (windows("ReFS"), windows("NTFS")),
        (RawDomain::Other, RawDomain::Other),
    ];
    let named = [ext4(), btrfs(), mac("apfs", true), windows("NTFS")];
    {
        let _forced = move_hooks::force_class(f.root(), Some(FROM), MoveArm::Stable);
        for (read, answered) in &unnamed {
            assert_eq!(&move_hooks::relabelled(f.root(), read.clone()), answered);
            assert_eq!(&move_hooks::relabelled(other.root(), read.clone()), read);
        }
        for read in &named {
            assert_eq!(&move_hooks::relabelled(f.root(), read.clone()), read);
        }
    }
    {
        let _forced = move_hooks::force_class(f.root(), None, MoveArm::Fallback);
        for (read, _) in &unnamed {
            assert_eq!(
                &move_hooks::relabelled(f.root(), read.clone()),
                read,
                "a forced fallback relabels nothing"
            );
        }
    }
    for (read, _) in &unnamed {
        assert_eq!(&move_hooks::relabelled(f.root(), read.clone()), read);
    }

    // The same through the one place a domain is read: the fixture's real
    // root, raw, then under a forced stable class, then fed.
    let rooted =
        crate::rooted_fs::RootedFs::open(f.root().to_path_buf(), 1024).expect("the fixture root");
    let dir = rooted.dir();
    let raw = read_domain(&*dir).unwrap();
    assert_eq!(rooted.domain_at("", &*dir).unwrap(), raw, "nothing forced");
    {
        let _forced = move_hooks::force_class(f.root(), None, MoveArm::Stable);
        let read = rooted.domain_at("", &*dir).unwrap();
        assert_eq!(read, move_hooks::relabelled(f.root(), raw.clone()));
        if matches!(raw, RawDomain::Other) {
            assert_eq!(read, raw, "a platform that is not read stays unread");
        } else {
            assert!(label(&read).is_some(), "forced, the root reads {read:?}");
        }
        let _fed = move_hooks::feed_domain(f.root(), "", tmpfs.clone());
        assert_eq!(rooted.domain_at("", &*dir).unwrap(), tmpfs, "a fed read");
    }
    // A handle of a filesystem no record names on any host, read at that
    // one place: forced, it reads as ext4 with every other field its own.
    #[cfg(target_os = "linux")]
    {
        let proc = std::fs::File::open("/proc").unwrap();
        let raw = read_domain(&proc).unwrap();
        assert_eq!(label(&raw), None, "procfs reads {raw:?}");
        assert_eq!(
            rooted.domain_at("proc", &proc).unwrap(),
            raw,
            "nothing forced"
        );
        let _forced = move_hooks::force_class(f.root(), None, MoveArm::Stable);
        let read = rooted.domain_at("proc", &proc).unwrap();
        let mut renamed = raw.clone();
        match &mut renamed {
            RawDomain::Linux { magic, .. } => *magic = 0xEF53,
            other => panic!("a Linux host read {other:?}"),
        }
        assert_eq!(read, renamed, "procfs, read under a forced stable class");
        assert_eq!(label(&read), Some("ext4"));
    }

    // The volume a move test runs on: forced where no filesystem is named
    // for the run, and the named one, classified by its own reads, where
    // one is.
    let unforced = classify(&f, FROM, TO);
    {
        let _volume = move_hooks::volume(f.root());
        assert_arm(&classify(&f, FROM, TO), MoveArm::Stable, "the test volume");
    }
    let after = classify(&f, FROM, TO);
    assert!(
        matches!((&unforced, &after), (Ok(before), Ok(after)) if before == after),
        "the fixture's own class before the test volume, {unforced:?}, and after it, {after:?}"
    );

    // One armed failure: the nth reach of its point at or under its item,
    // under its own scope, and no other.
    let _fed = feed(&f, &reads(&ext4(), &MOVE));
    let _fed_other = feed(&other, &reads(&ext4(), &MOVE));
    {
        let _failing = move_hooks::fail_at(f.root(), "notes", Point::DomainRead, 2);
        let found = classify(&f, FROM, TO);
        assert!(
            matches!(&found, Err(ChanError::Io(message)) if message.contains("notes/a.md")),
            "the second read at or under notes: {found:?}"
        );
        assert_arm(
            &classify(&f, FROM, TO),
            MoveArm::Stable,
            "the reaches after it",
        );
    }
    drop(move_hooks::fail_at(f.root(), "", Point::DomainRead, 1));
    assert_arm(
        &classify(&f, FROM, TO),
        MoveArm::Stable,
        "a failure dropped unmet",
    );
    {
        let _failing = move_hooks::fail_at(f.root(), "note", Point::DomainRead, 1);
        let found = classify(&f, FROM, TO);
        assert_arm(
            &found,
            MoveArm::Stable,
            "an item that only begins like a folder",
        );
        let _failing = move_hooks::fail_at(f.root(), "archive/a.md", Point::DomainRead, 1);
        let found = classify(&f, FROM, TO);
        assert_arm(&found, MoveArm::Stable, "an item below every read");
    }
    {
        let _failing = move_hooks::fail_at(other.root(), "", Point::DomainRead, 1);
        assert_arm(
            &classify(&f, FROM, TO),
            MoveArm::Stable,
            "another scope's failure",
        );
        let found = classify(&other, FROM, TO);
        assert!(
            matches!(&found, Err(ChanError::Io(message)) if message.contains("the workspace root")),
            "the first read under the scope it was armed for: {found:?}"
        );
    }
    {
        let stage = Point::Store(Stage::Create);
        let _failing = move_hooks::fail_at(f.root(), "", stage, 1);
        assert_arm(
            &classify(&f, FROM, TO),
            MoveArm::Stable,
            "another point's failure",
        );
    }

    // The stages of a store reach the same observers as points, the store's
    // root their scope.
    let home = tempfile::tempdir().unwrap();
    let store = crate::SidecarStore::open(home.path().join("records"), home.path(), 1 << 20)
        .expect("a store");
    let direct = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&direct);
    let store_root = store.root().to_path_buf();
    let _direct = stages::observe(move |root, rel, stage| {
        if root == store_root {
            seen.lock()
                .unwrap()
                .push((Point::Store(stage), rel.to_string()));
        }
        Ok(())
    });
    let log = move_hooks::log(&[store.root()]);
    let tree = move_hooks::log(&[f.root()]);
    let bytes = crate::fs_ops::AtomicWriteKind::Bytes;
    let written = store.publish_record("moves/one.json", bytes, |sink| sink.write_chunk(b"{}"));
    assert!(written.into_result().is_ok(), "a record is published");
    let direct = direct.lock().unwrap().clone();
    assert!(
        direct.contains(&(
            Point::Store(Stage::PublishStart),
            "moves/one.json".to_string()
        )),
        "a publication reaches its stages: {direct:?}"
    );
    assert_eq!(log.entries(), direct, "the store's stages as points");
    assert_eq!(
        tree.entries(),
        vec![],
        "a workspace root's log of a store's stages"
    );
    {
        let stage = Point::Store(Stage::PublishStart);
        let _failing = move_hooks::fail_at(store.root(), "moves", stage, 1);
        let beside =
            store.publish_record("moves-held/one.json", bytes, |sink| sink.write_chunk(b"{}"));
        let beside = beside.into_result();
        assert!(
            beside.is_ok(),
            "a stage beside the item is not failed: {beside:?}"
        );
        let under = store.publish_record("moves/two.json", bytes, |sink| sink.write_chunk(b"{}"));
        let under = under.into_result();
        assert!(
            matches!(&under, Err(ChanError::Io(message)) if message.contains("PublishStart")),
            "a stage under the item is failed: {under:?}"
        );
    }
}

#[test]
fn a_read_tells_an_unanswered_identity_from_a_failed_one() {
    // Windows: the codes a filesystem answers for a query it does not
    // implement are no answer, the code of a handle with no path of the
    // form asked for is its own answer, and everything else is a failure.
    for code in [1, 50, 87] {
        assert_eq!(refused(Some(code)), Refused::Unanswered, "code {code}");
    }
    assert_eq!(refused(Some(3)), Refused::NoSuchPath);
    for code in [0, 2, 5, 6, 21, 32, 53, 64, 1005, -1] {
        assert_eq!(refused(Some(code)), Refused::Failed, "code {code}");
    }
    assert_eq!(refused(None), Refused::Failed, "an error with no code");

    // Linux: what one handle's read is made of. The fixture's root gives a
    // real `statx` answer, whose mask and ids are then set by hand.
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{statx, AtFlags, StatxFlags};
        use rustix::io::Errno;

        const MNT_ID: u32 = 0x1000;
        const SUBVOL: u32 = 0x8000;
        let f = fixture();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(f.disk(), cap_std::ambient_authority()).unwrap();
        let mut entry = statx(&dir, "", AtFlags::EMPTY_PATH, StatxFlags::BASIC_STATS).unwrap();
        let dev = rustix::fs::makedev(entry.stx_dev_major, entry.stx_dev_minor);
        let unasked = || -> rustix::io::Result<(u64, u64)> { panic!("fstat was asked") };
        let folded = 0x1122_3344_5566_7788;
        let read = |mount_id, subvol, dev, ino| RawDomain::Linux {
            magic: 0xEF53,
            fsid: [0x5566_7788, 0x1122_3344],
            mount_id,
            subvol,
            dev,
            ino,
        };

        // Both ids returned: the mask holds their bits.
        entry.stx_mask |= MNT_ID | SUBVOL;
        entry.stx_mnt_id = 77;
        entry.stx_subvol = 258;
        assert_eq!(
            linux::domain(0xEF53, folded, Ok(entry), unasked).unwrap(),
            read(Some(77), Some(258), dev, entry.stx_ino),
            "a mount id and a subvolume id the mask says were returned"
        );
        // Neither returned: what the fields hold is not an answer.
        entry.stx_mask &= !(MNT_ID | SUBVOL);
        assert_eq!(
            linux::domain(0xEF53, folded, Ok(entry), unasked).unwrap(),
            read(None, None, dev, entry.stx_ino),
            "ids the mask does not say were returned"
        );
        entry.stx_mask |= MNT_ID;
        assert_eq!(
            linux::domain(0xEF53, folded, Ok(entry), unasked).unwrap(),
            read(Some(77), None, dev, entry.stx_ino),
            "a mount id returned and no subvolume id"
        );

        // No `statx` at all is no mount id, the device and inode `fstat`'s.
        let missing = linux::domain(0xEF53, folded, Err(Errno::NOSYS), || Ok((2049, 12)));
        assert_eq!(
            missing.as_ref().ok(),
            Some(&read(None, None, 2049, 12)),
            "a system with no statx: {missing:?}"
        );
        // Such a read, fed at every path of a move, is the fallback.
        let unanswered = missing.unwrap();
        let fed: Reads = MOVE.iter().map(|rel| (*rel, unanswered.clone())).collect();
        let found = classify_fed(&f, &fed, FROM, TO);
        assert_arm(&found, MoveArm::Fallback, "a volume read with no statx");

        // Any other failure of `statx`, and a failed `fstat` behind a
        // missing one, is the read's failure and names the call.
        for errno in [Errno::ACCESS, Errno::PERM, Errno::BADF, Errno::IO] {
            let failed = linux::domain(0xEF53, folded, Err(errno), unasked);
            assert!(
                matches!(&failed, Err(error) if error.to_string().starts_with("statx: ")
                    && error.raw_os_error().is_none()
                    && error.kind() == std::io::Error::from(errno).kind()),
                "statx failing with {errno:?}: {failed:?}"
            );
        }
        let failed = linux::domain(0xEF53, folded, Err(Errno::NOSYS), || Err(Errno::BADF));
        assert!(
            matches!(&failed, Err(error) if error.to_string().starts_with("fstat: ")),
            "no statx and a failed fstat: {failed:?}"
        );
    }
}

/// Observe the fixture's source file with `fed` standing in for the reads of
/// the root, of the file's folder and of the file. Every read the
/// observation makes must be one of them, so that what it judges is the fed
/// volume and never the one the test happens to run on.
#[track_caller]
fn observe_fed(f: &Fixture, fed: &[(&'static str, RawDomain)]) -> crate::Observed {
    let _fed = feed(f, fed);
    let log = move_hooks::log(&[f.root()]);
    let observed = crate::Landed::observe(&f.workspace, FROM);
    for read in domain_reads(&log) {
        assert!(
            fed.iter().any(|(rel, _)| *rel == read),
            "the read of {read:?} was not fed (observing {FROM})"
        );
    }
    observed
}

#[test]
fn a_replayed_record_enforces_its_subvolume_where_it_holds_one() {
    use crate::{Proof, Unproved};

    let f = fixture();
    // The reads of the root, of the file's folder and of the file on one
    // btrfs volume, each with the subvolume id the kernel answered there.
    let answering = |root: Option<u64>, folder: Option<u64>, file: Option<u64>| {
        let fed = reads(&btrfs(), &["", "notes", FROM]);
        let fed = but(fed, "", subvol(root));
        let fed = but(fed, "notes", subvol(folder));
        but(fed, FROM, subvol(file))
    };
    let throughout = |id: Option<u64>| answering(id, id, id);

    // What the record holds, what the live reads answer, and whether the
    // live file proves the record's image.
    let rows = [
        (
            "the recorded subvolume at every live read",
            Some(256),
            throughout(Some(256)),
            Proof::Proved,
        ),
        (
            "another subvolume than the recorded one at every live read",
            Some(256),
            throughout(Some(257)),
            Proof::Unproved(Unproved::Identity),
        ),
        (
            "a recorded subvolume and none at any live read",
            Some(256),
            throughout(None),
            Proof::Unproved(Unproved::Identity),
        ),
        (
            "no subvolume recorded and none at any live read",
            None,
            throughout(None),
            Proof::Proved,
        ),
        (
            "no subvolume recorded and one subvolume at every live read",
            None,
            throughout(Some(256)),
            Proof::Proved,
        ),
        (
            "no subvolume recorded and the file in another subvolume than the root",
            None,
            answering(Some(256), Some(256), Some(257)),
            Proof::Unproved(Unproved::Domain),
        ),
        (
            "no subvolume recorded and the folder in another subvolume than the root",
            None,
            answering(Some(256), Some(257), Some(256)),
            Proof::Unproved(Unproved::Domain),
        ),
        (
            "no subvolume recorded, one at the root and none at the file",
            None,
            answering(Some(256), Some(256), None),
            Proof::Unproved(Unproved::Domain),
        ),
    ];
    for (name, recorded, live, expected) in &rows {
        // The image a record holds of the file: what an observation read
        // while every read answered the recorded subvolume, or none.
        let image = observe_fed(&f, &throughout(*recorded)).evidence();
        let image = image.unwrap_or_else(|| panic!("{name}: no file was read for the record"));
        assert_eq!(
            image.root.as_ref().map(|root| root.subvol),
            Some(*recorded),
            "{name}: the subvolume the record holds"
        );
        let found = observe_fed(&f, live).against(&image);
        assert_eq!(
            found, *expected,
            "{name}: recorded {recorded:?}, live reads {live:?}"
        );
    }
}

#[test]
fn a_stable_volume_answers_every_inode_on_the_roots_device() {
    let f = fixture();

    // Linux: an inode is an answer only where the mask the kernel returned
    // says so. The fixture's root gives a real `statx` answer, read as an
    // ext4 volume with a mount id.
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{statx, AtFlags, StatxFlags};

        const INO: u32 = 0x100;
        const MNT_ID: u32 = 0x1000;
        let dir =
            cap_std::fs::Dir::open_ambient_dir(f.disk(), cap_std::ambient_authority()).unwrap();
        let mut entry = statx(&dir, "", AtFlags::EMPTY_PATH, StatxFlags::BASIC_STATS).unwrap();
        let unasked = || -> rustix::io::Result<(u64, u64)> { panic!("fstat was asked") };
        let folded = 0x1122_3344_5566_7788;
        entry.stx_mask |= MNT_ID;
        entry.stx_mnt_id = 77;
        assert!(
            entry.stx_mask & INO != 0 && entry.stx_ino != 0,
            "the fixture's root answers an inode: mask {:#x}, inode {}",
            entry.stx_mask,
            entry.stx_ino
        );
        let answered = linux::domain(0xEF53, folded, Ok(entry), unasked).unwrap();
        entry.stx_mask &= !INO;
        let unanswered = linux::domain(0xEF53, folded, Ok(entry), unasked).unwrap();

        let everywhere: Reads = MOVE.iter().map(|rel| (*rel, answered.clone())).collect();
        let found = classify_fed(&f, &everywhere, FROM, TO);
        assert_arm(
            &found,
            MoveArm::Stable,
            "an inode the returned mask says was answered, at every read",
        );
        // The same answer with the inode's bit not returned, at one read:
        // what the field holds is not an answer.
        for rel in MOVE {
            let fed = but(everywhere.clone(), rel, |read| *read = unanswered.clone());
            let found = classify_fed(&f, &fed, FROM, TO);
            assert_arm(
                &found,
                MoveArm::Fallback,
                &format!("an inode the returned mask does not say was answered, at {rel:?}"),
            );
        }
    }

    // Linux: every read is on the root's device. One read on another
    // device, every other identity the root's, is another subvolume or
    // mount than the root's, whatever else it answers.
    let off_device = |read: &mut RawDomain| match read {
        RawDomain::Linux { dev, .. } => *dev += 1,
        other => panic!("{other:?} has no device of this kind"),
    };
    for (name, volume) in [("ext4", ext4()), ("btrfs", btrfs())] {
        let found = classify_fed(&f, &reads(&volume, &MOVE), FROM, TO);
        assert_arm(
            &found,
            MoveArm::Stable,
            &format!("{name}, every read on the root's device"),
        );
        for rel in MOVE {
            let fed = but(reads(&volume, &MOVE), rel, off_device);
            let found = classify_fed(&f, &fed, FROM, TO);
            assert_arm(
                &found,
                MoveArm::Fallback,
                &format!("{name}, another device at {rel:?} than at every other read"),
            );
        }
    }
}

#[test]
fn a_volume_uuid_is_asked_of_a_local_apfs_handle_alone() {
    use std::cell::Cell;

    type Answer = fn() -> std::io::Result<Option<[u8; 16]>>;
    let answering: Answer = || Ok(Some(UUID));
    let holding_none: Answer = || Ok(None);
    let invalid: Answer = || Err(std::io::Error::from_raw_os_error(22));
    let unsupported: Answer = || Err(std::io::Error::from_raw_os_error(45));
    let failing: Answer = || Err(std::io::Error::from_raw_os_error(5));
    let denied: Answer = || Err(std::io::Error::from_raw_os_error(13));

    let f = fixture();
    // The UUID of one handle's read, and how many times the system was
    // asked for it.
    let decide = |fs_type: &str, local: bool, answer: Answer| {
        let asks = Cell::new(0_u32);
        let found = apfs_uuid(fs_type, local, || {
            asks.set(asks.get() + 1);
            answer()
        });
        (found, asks.get())
    };
    // The class of a move whose every read is of a volume of this type,
    // the UUID as it was decided.
    let class = |fs_type: &str, local: bool, decided: Option<[u8; 16]>| {
        let fed = every(reads(&mac(fs_type, local), &MOVE), uuid(decided));
        classify_fed(&f, &fed, FROM, TO)
    };

    // A handle that is not on local APFS is never asked, whatever the ask
    // would answer, an error included: it has no UUID, its read does not
    // fail, and its move is the fallback's.
    let others = [
        ("hfs", "hfs", true),
        ("apfs that is not local", "apfs", false),
        ("smbfs", "smbfs", false),
        ("a type that only begins like apfs", "apfsx", true),
    ];
    let would = [
        ("answer a UUID", answering),
        ("fail", failing),
        ("be refused", denied),
        ("not answer", invalid),
    ];
    for (name, fs_type, local) in others {
        for (how, answer) in would {
            let (found, asks) = decide(fs_type, local, answer);
            assert_eq!(
                asks, 0,
                "{name}, where the ask would {how}: the times the UUID was asked"
            );
            assert!(
                matches!(found, Ok(None)),
                "{name}, where the ask would {how}: {found:?}"
            );
            assert_arm(
                &class(fs_type, local, None),
                MoveArm::Fallback,
                &format!("{name}, where the ask would {how}"),
            );
        }
    }

    // A handle on local APFS is asked once. A volume that answers no UUID
    // is not a failure, and its move is the fallback's.
    let asked = [
        ("a UUID answered", answering, Some(UUID), MoveArm::Stable),
        (
            "an answer that holds no UUID",
            holding_none,
            None,
            MoveArm::Fallback,
        ),
        (
            "an attribute the volume refuses as invalid",
            invalid,
            None,
            MoveArm::Fallback,
        ),
        (
            "an attribute the volume does not support",
            unsupported,
            None,
            MoveArm::Fallback,
        ),
    ];
    for (name, answer, expected, arm) in asked {
        let (found, asks) = decide("apfs", true, answer);
        assert_eq!(asks, 1, "local apfs, {name}: the times the UUID was asked");
        assert_eq!(
            found.as_ref().ok(),
            Some(&expected),
            "local apfs, {name}: {found:?}"
        );
        assert_arm(
            &class("apfs", true, expected),
            arm,
            &format!("local apfs, {name}"),
        );
    }
    // Any other failure of the ask is the read's failure, named for the
    // call.
    for (name, answer) in [("an I/O error", failing), ("a refusal", denied)] {
        let (found, asks) = decide("apfs", true, answer);
        assert_eq!(asks, 1, "local apfs, {name}: the times the UUID was asked");
        assert!(
            matches!(&found, Err(error) if error.to_string().starts_with("fgetattrlist: ")),
            "local apfs, {name}: {found:?}"
        );
    }
}

#[test]
fn a_volume_guid_is_read_from_the_whole_volume_name_alone() {
    let upper = GUID.to_ascii_uppercase();
    let accepted = [
        format!(r"\\?\Volume{{{GUID}}}\"),
        format!(r"\\?\Volume{{{GUID}}}\notes\a.md"),
        format!(r"\\?\Volume{{{upper}}}\notes"),
        // A folder named like a volume, below the volume's own name.
        format!(r"\\?\Volume{{{GUID}}}\Volume{{{OTHER_GUID}}}\a.md"),
    ];
    for path in &accepted {
        assert_eq!(
            volume_path_guid(path).as_deref(),
            Some(GUID),
            "the volume of {path}"
        );
    }

    let refused = [
        ("nothing", String::new()),
        (
            "no separator after the closing brace",
            format!(r"\\?\Volume{{{GUID}}}"),
        ),
        (
            "a name that goes on after the closing brace",
            format!(r"\\?\Volume{{{GUID}}}notes\a.md"),
        ),
        (
            "another separator after the closing brace",
            format!(r"\\?\Volume{{{GUID}}}/notes/a.md"),
        ),
        ("no prefix", format!(r"Volume{{{GUID}}}\")),
        ("another prefix", format!(r"\\.\Volume{{{GUID}}}\")),
        (
            "the prefix in another case",
            format!(r"\\?\volume{{{GUID}}}\"),
        ),
        (
            "a share with a folder named like a volume",
            format!(r"\\?\UNC\server\share\Volume{{{GUID}}}\a.md"),
        ),
        (
            "a drive with a folder named like a volume",
            format!(r"\\?\C:\Volume{{{GUID}}}\a.md"),
        ),
        ("no braces", format!(r"\\?\Volume{GUID}\")),
        ("no closing brace", format!(r"\\?\Volume{{{GUID}\")),
        ("no opening brace", format!(r"\\?\Volume{GUID}}}\")),
        ("nothing between the braces", r"\\?\Volume{}\".to_string()),
        (
            "a GUID one digit short",
            format!(r"\\?\Volume{{{}}}\", &GUID[..35]),
        ),
        ("a GUID one digit long", format!(r"\\?\Volume{{{GUID}0}}\")),
        (
            "a GUID with no hyphens",
            format!(r"\\?\Volume{{{}}}\", GUID.replace('-', "")),
        ),
        (
            "digits where the hyphens are",
            format!(r"\\?\Volume{{{}}}\", GUID.replace('-', "0")),
        ),
        (
            "a hyphen one place early",
            r"\\?\Volume{8e1d7f2-a3b4c-4d5e-9f60-718293a4b5c6}\".to_string(),
        ),
        (
            "a digit that is not hex",
            format!(r"\\?\Volume{{{}}}\", GUID.replacen('8', "g", 1)),
        ),
        (
            "text that is no GUID",
            r"\\?\Volume{the volume of the notes}\".to_string(),
        ),
    ];
    for (name, path) in &refused {
        assert_eq!(volume_path_guid(path), None, "{name}: {path}");
    }
}
