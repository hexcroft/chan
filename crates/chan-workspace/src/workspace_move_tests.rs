use super::*;
use crate::file_identity::file_at;
use crate::fs_ops::{Published, WriteFailure};
use crate::library::Library;
use crate::move_hooks::{self, Point};
use crate::move_intent::Stamp;
use crate::move_volume::{label, RootVolume};
use crate::rooted_fs::{Look, LookedFile, ObservedRead};
use crate::workspace::{AtomicWriteKind, FileStat};
use sha2::{Digest as _, Sha256};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The fixture's one file and what it holds.
const FILE: &str = "notes/a.md";
const TEXT: &str = "alpha\n";

/// A registered workspace over a directory of its own that holds the file
/// `notes/a.md`, with the volume of a move test chosen for its root.
struct Fixture {
    workspace: Arc<Workspace>,
    library: Library,
    dir: tempfile::TempDir,
    _config: tempfile::TempDir,
    _volume: move_hooks::Fed,
}

fn open(library: &Library, root: &Path) -> Arc<Workspace> {
    let workspace = library.open_workspace(root).unwrap();
    workspace.stop_open_recovery();
    workspace
}

fn fixture() -> Fixture {
    let config = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("notes")).unwrap();
    std::fs::write(dir.path().join(FILE), TEXT).unwrap();
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(dir.path()).unwrap();
    let workspace = open(&library, dir.path());
    let volume = move_hooks::volume(workspace.root());
    Fixture {
        workspace,
        library,
        dir,
        _config: config,
        _volume: volume,
    }
}

impl Fixture {
    /// The root as the workspace knows it, the key of every feed and point.
    fn root(&self) -> &Path {
        self.workspace.root()
    }

    /// The root's directory, for what a test does to the tree itself.
    fn disk(&self) -> &Path {
        self.dir.path()
    }

    fn observe(&self, path: &str) -> Observed {
        Landed::observe(&self.workspace, path)
    }

    /// Close the workspace, run `between` with the root it was registered
    /// at, and open a workspace on that root again.
    fn reopen<T>(self, between: impl FnOnce(&Path) -> T) -> (Fixture, T) {
        let Fixture {
            workspace,
            library,
            dir,
            _config,
            _volume,
        } = self;
        let root = workspace.root().to_path_buf();
        drop(workspace);
        let armed = between(&root);
        let workspace = open(&library, dir.path());
        let reopened = Fixture {
            workspace,
            library,
            dir,
            _config,
            _volume,
        };
        (reopened, armed)
    }
}

/// What an observation answered, without what it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Saw {
    Read,
    Unproved(Unproved),
    Unobserved(Unobserved),
}

fn saw(observed: &Observed) -> Saw {
    match &observed.observation {
        Observation::Read(_) => Saw::Read,
        Observation::Unproved(why) => Saw::Unproved(*why),
        Observation::Unobserved(why, _) => Saw::Unobserved(*why),
    }
}

/// An observation's answer in words, for an assertion's message.
fn said(observed: &Observed) -> String {
    match &observed.observation {
        Observation::Read(read) => {
            format!("read {} bytes at {}", read.bytes.len(), observed.rel)
        }
        Observation::Unproved(why) => format!("unproved, {why:?}"),
        Observation::Unobserved(why, error) => format!("unobserved, {why:?}: {error}"),
    }
}

fn assert_saw(observed: &Observed, expected: Saw, arm: &str) {
    assert_eq!(saw(observed), expected, "{arm}: {}", said(observed));
}

fn present(look: Look) -> LookedFile {
    match look {
        Look::Present(looked) => looked,
        other => panic!("the fixture's file was not read: {other:?}"),
    }
}

/// The number a look at `path` by its name answers, with no seam between.
fn number_at_path(path: &Path) -> FileNumber {
    let found = FileNumber::at_path(path).unwrap();
    found
        .unwrap_or_else(|| panic!("nothing at {}", path.display()))
        .0
}

/// The read of where the fixture's root lives, as an observation reads it.
fn root_domain(f: &Fixture) -> RawDomain {
    let fs = &f.workspace.fs;
    fs.domain_at("", &*fs.dir()).unwrap()
}

/// `domain` as a read of another mount or volume answers.
fn elsewhere(domain: &RawDomain) -> RawDomain {
    let mut other = domain.clone();
    match &mut other {
        RawDomain::Linux { mount_id, .. } => *mount_id = mount_id.map(|id| id + 1),
        RawDomain::Mac { dev, .. } => *dev += 1,
        RawDomain::Windows { serial, .. } => *serial += 1,
        RawDomain::Other => panic!("this platform reads no volume to stand beside"),
    }
    other
}

/// Run `step` at the `nth` reach, counted from one, of `point` under `root`,
/// on the thread that reaches it.
fn at_reach(
    root: &Path,
    point: Point,
    nth: usize,
    step: impl Fn() + Send + Sync + 'static,
) -> move_hooks::Observing {
    let root = root.to_path_buf();
    let reaches = AtomicUsize::new(0);
    move_hooks::observe(move |reached| {
        if reached.scope == root
            && reached.point == point
            && reaches.fetch_add(1, Ordering::SeqCst) + 1 == nth
        {
            step();
        }
        Ok(())
    })
}

/// Put another file with the same bytes and modification time at the name
/// `path`: the file that had the name loses it.
fn swap_for_a_copy(path: &Path) {
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    let copy = path.with_extension("swap");
    std::fs::copy(path, &copy).unwrap();
    let handle = std::fs::File::options().write(true).open(&copy).unwrap();
    handle.set_modified(modified).unwrap();
    drop(handle);
    std::fs::rename(&copy, path).unwrap();
}

/// A directory moved aside from its path, removed when the value drops.
#[cfg(unix)]
struct Aside(std::path::PathBuf);

#[cfg(unix)]
impl Drop for Aside {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Move the directory at `disk` aside and put a new, empty one at its path.
#[cfg(unix)]
fn replace_root(disk: &Path) -> Aside {
    let aside = disk.with_extension("aside");
    std::fs::rename(disk, &aside).unwrap();
    std::fs::create_dir(disk).unwrap();
    Aside(aside)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The two parts a file number is displayed as: its device or volume serial
/// number, and its inode or file id.
fn parts(number: FileNumber) -> (String, String) {
    let text = number.to_string();
    let (volume, id) = text.split_once(':').unwrap();
    (volume.to_string(), id.to_string())
}

/// The keys of a move's record before its digest, in their sequence.
const KEYS: [&str; 23] = [
    "format",
    "intent_id",
    "order",
    "src",
    "dst",
    "kind",
    "src_identity",
    "parents",
    "case_only",
    "private_leaf",
    "probe_leaf",
    "placeholder",
    "case_spare",
    "beside",
    "lineage_tmp",
    "aliases",
    "moved_lineages",
    "sources",
    "files",
    "installed",
    "state",
    "created_at",
    "completed_at",
];

/// The path the done records of these tests moved the fixture's file from.
const DONE_FROM: &str = "drafts/a.md";

/// The bytes of a done record of the move of `drafts/a.md` to the fixture's
/// file, written key by key as a record is spelled: `identity` is its
/// `src_identity`, `dev` the device its stamps carry (a JSON string, or
/// `null` in a record of the Windows shape), `entry` the landed file's
/// inode or file id and `parent` that of its folders.
fn done(id: &str, identity: &str, dev: &str, entry: &str, parent: &str) -> Vec<u8> {
    let sha = hex(&Sha256::digest(TEXT));
    let len = TEXT.len();
    let stamp = format!(r#"{{"dev":{dev},"id":"{parent}"}}"#);
    let landed = format!(r#"{{"id":"{entry}","len":"{len}","sha256":"{sha}","version":"7"}}"#);
    let epoch = "00112233445566778899aabbccddeeff";
    let null = || "null".to_string();
    let values = [
        "1".to_string(),
        format!(r#""{id}""#),
        r#""12""#.to_string(),
        format!(r#""{DONE_FROM}""#),
        format!(r#""{FILE}""#),
        r#""file""#.to_string(),
        identity.to_string(),
        format!(r#"{{"src":{stamp},"dst":{stamp}}}"#),
        "false".to_string(),
        null(),
        null(),
        null(),
        null(),
        null(),
        null(),
        "[]".to_string(),
        format!(
            r#"[{{"path":"{DONE_FROM}","epoch":"{epoch}","new_path":"{FILE}","landed":{landed}}}]"#
        ),
        format!(
            r#"[{{"path":"{DONE_FROM}","new_path":"{FILE}","kind":"document","state":"clean","dev":{dev},"id":"{entry}","len":"{len}","sha256":"{sha}"}}]"#
        ),
        "[]".to_string(),
        "true".to_string(),
        r#""Done""#.to_string(),
        r#""1798400000000""#.to_string(),
        r#""1798400000500""#.to_string(),
    ];
    let digest = hex(&Sha256::digest(format!("[{}]", values.join(","))));
    let fields: Vec<String> = KEYS
        .iter()
        .zip(&values)
        .map(|(key, value)| format!(r#""{key}":{value}"#))
        .collect();
    format!(r#"{{{},"sha256":"{digest}"}}"#, fields.join(",")).into_bytes()
}

/// The `src_identity` a record written under the root read as `domain`,
/// whose directory is numbered `root`, gives the entry numbered `entry`,
/// spelled from the read's own fields.
fn identity(domain: &RawDomain, root: FileNumber, entry: FileNumber) -> String {
    let fs = label(domain).expect("the fixture's root is on a volume a record can name");
    let ((volume, root_id), (_, id)) = (parts(root), parts(entry));
    match domain {
        RawDomain::Linux { fsid, subvol, .. } => {
            let subvol = subvol.map_or("null".to_string(), |subvol| format!(r#""{subvol}""#));
            let (low, high) = (fsid[0], fsid[1]);
            format!(
                r#"{{"fs":"{fs}","root_dev":"{volume}","root_ino":"{root_id}","dev":"{volume}","ino":"{id}","volume":{{"fsid":["{low}","{high}"],"uuid":null}},"subvol":{subvol}}}"#
            )
        }
        RawDomain::Mac { volume_uuid, .. } => {
            let uuid = hex(&volume_uuid.expect("the fixture's volume has a UUID"));
            let uuid = [
                &uuid[..8],
                &uuid[8..12],
                &uuid[12..16],
                &uuid[16..20],
                &uuid[20..],
            ]
            .join("-");
            format!(
                r#"{{"fs":"{fs}","root_dev":"{volume}","root_ino":"{root_id}","dev":"{volume}","ino":"{id}","volume":{{"fsid":null,"uuid":"{uuid}"}},"subvol":null}}"#
            )
        }
        RawDomain::Windows {
            volume_guid,
            serial,
            ..
        } => {
            let guid = volume_guid
                .as_deref()
                .expect("the fixture's volume has a GUID");
            format!(
                r#"{{"fs":"{fs}","volume_guid":"{guid}","serial":"{serial}","root_id":"{root_id}","id":"{id}"}}"#
            )
        }
        RawDomain::Other => panic!("this platform reads no volume a record can name"),
    }
}

/// The device a record of `domain`'s shape gives its stamps, as JSON: the
/// device `device` moved by `off`, or `null` in the Windows shape.
fn stamp_device(domain: &RawDomain, device: &str, off: u64) -> String {
    match domain {
        RawDomain::Windows { .. } => "null".to_string(),
        _ => format!(r#""{}""#, device.parse::<u64>().unwrap() + off),
    }
}

/// Put `record` in the fixture's store as the record of the move `id`.
fn seed(f: &Fixture, id: &str, record: &[u8]) {
    f.workspace.move_store().unwrap();
    let moves = f.workspace.paths().editor_sessions.join("moves");
    std::fs::create_dir_all(&moves).unwrap();
    std::fs::write(moves.join(format!("{id}.json")), record).unwrap();
}

/// The image the done record `id` of the fixture's store vouches for.
fn landed(f: &Fixture, id: &str) -> Landed {
    let mappings = f.workspace.move_store().unwrap().done_mappings().unwrap();
    let mapping = mappings.iter().find(|mapping| mapping.intent_id() == id);
    let mapping = mapping.unwrap_or_else(|| panic!("the store answered no done record {id}"));
    let (_, new_path, _, landed) = mapping.lineages().next().unwrap();
    assert_eq!(new_path, FILE, "the record {id} lands the fixture's file");
    landed.clone()
}

/// The read an observation kept.
fn kept(observed: &Observed) -> &ObservedRead {
    match &observed.observation {
        Observation::Read(read) => read,
        _ => panic!("no file was read: {}", said(observed)),
    }
}

/// The two judged text writers a judgment guards.
#[derive(Clone, Copy, Debug)]
enum Writer {
    Whole,
    Staged,
}

fn write_judged(
    workspace: &Workspace,
    writer: Writer,
    judgment: FileJudgment,
    text: &str,
) -> std::result::Result<FileStat, WriteFailure> {
    match writer {
        Writer::Whole => workspace.write_text_judged_reported(FILE, judgment, text),
        Writer::Staged => {
            let staged = workspace
                .stage_atomic_stream(FILE, AtomicWriteKind::Text, |_| Ok(()))
                .unwrap();
            workspace.publish_staged_text_judged(staged, judgment, text)
        }
    }
}

/// Both writers, each with a judgment of `observed`, must refuse as a
/// conflict that published nothing, and the name must still hold `holds`.
fn assert_both_writers_conflict(f: &Fixture, observed: &Observed, holds: &str, arm: &str) {
    for writer in [Writer::Whole, Writer::Staged] {
        let judgment = observed.judgment().unwrap();
        let wrote = write_judged(&f.workspace, writer, judgment, "fresh\n");
        assert!(
            matches!(
                wrote,
                Err(WriteFailure {
                    error: ChanError::WriteConflict { .. },
                    published: Published::No,
                })
            ),
            "{arm}, {writer:?}: {wrote:?}"
        );
        let now = std::fs::read_to_string(f.disk().join(FILE)).unwrap();
        assert_eq!(now, holds, "{arm}, {writer:?}: what the name holds");
    }
}

/// The paths under `root` this process holds a descriptor of.
#[cfg(target_os = "linux")]
fn held_under(root: &Path) -> Vec<std::path::PathBuf> {
    let mut held = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        if let Ok(target) = std::fs::read_link(entry.path()) {
            if target != root && target.starts_with(root) {
                held.push(target);
            }
        }
    }
    held.sort();
    held
}

#[test]
fn looked_files_project_their_full_file_number() {
    let f = fixture();
    let fs = &f.workspace.fs;
    let path = f.disk().join(FILE);

    // A look's number is the one an independent look at the name answers.
    let number = present(fs.look(FILE)).file_number().unwrap();
    assert_eq!(number, number_at_path(&path), "the handle and the name");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(number, move_hooks::number_unix(meta.dev(), meta.ino()));
        assert_eq!(number.to_string(), format!("{}:{}", meta.dev(), meta.ino()));
    }
    assert_eq!(f.observe(FILE).number(), Some(number), "an observation's");

    // Two hard links are one file; a copy is another.
    std::fs::hard_link(&path, f.disk().join("notes/link.md")).unwrap();
    std::fs::copy(&path, f.disk().join("notes/copy.md")).unwrap();
    let link = present(fs.look("notes/link.md")).file_number().unwrap();
    let copy = present(fs.look("notes/copy.md")).file_number().unwrap();
    assert_eq!(link, number, "a second link of the file");
    assert_ne!(copy, number, "a copy of the file");
    assert_eq!(f.observe("notes/link.md").number(), Some(number));
    assert_eq!(f.observe("notes/copy.md").number(), Some(copy));

    // Two files numbered as Windows numbers them, their ids equal in the
    // low 64 bits and different above, stay two files.
    {
        let id = |high: u8| {
            let mut id = [0u8; 16];
            id[..8].copy_from_slice(&[0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe]);
            id[8] = high;
            id
        };
        let (first, second) = (
            move_hooks::number_of_id_info(7, id(1)),
            move_hooks::number_of_id_info(7, id(2)),
        );
        let _first = move_hooks::feed_number(f.root(), FILE, first);
        let _second = move_hooks::feed_number(f.root(), "notes/copy.md", second);
        let (one, other) = (f.observe(FILE), f.observe("notes/copy.md"));
        assert_saw(&one, Saw::Read, "a file fed a 128-bit id");
        assert_saw(&other, Saw::Read, "a second file fed a 128-bit id");
        assert_ne!(
            one.number(),
            other.number(),
            "ids that differ only above their low 64 bits"
        );
        let shown = one.number().map(|number| number.to_string());
        assert_eq!(shown, Some(format!("7:{}", hex(&id(1)))), "all 128 bits");
    }
    assert_eq!(
        f.observe(FILE).number(),
        Some(number),
        "once the feed ended"
    );

    // The number kept at the open is the opened directory's, not that of
    // another directory put at the root's path.
    #[cfg(unix)]
    {
        let kept = fs.root_number();
        assert_eq!(kept, Some(number_at_path(f.root())), "the root as opened");
        let _aside = replace_root(f.disk());
        assert_ne!(
            Some(number_at_path(f.root())),
            kept,
            "another directory at the root's path"
        );
        assert_eq!(
            fs.root_number(),
            kept,
            "the kept number stays the opened one"
        );
    }
}

#[test]
fn a_root_replaced_at_its_path_no_longer_stands() {
    let f = fixture();
    let stood = Observed::root_stands(&f.workspace);
    assert!(stood.is_ok(), "a fresh fixture: {stood:?}");

    // A step of the check that fails is the check's failure, never `Ok`.
    for (point, arm) in [
        (Point::ObserveRootCheck, "the check's own point"),
        (Point::NumberRead, "the read of the root's number"),
    ] {
        let _failing = move_hooks::fail_at(f.root(), "", point, 1);
        let stood = Observed::root_stands(&f.workspace);
        assert!(matches!(stood, Err(ChanError::Io(_))), "{arm}: {stood:?}");
    }
    let stood = Observed::root_stands(&f.workspace);
    assert!(stood.is_ok(), "with nothing failing: {stood:?}");

    // Another number at the registered path, fed after the open, with the
    // directory itself untouched: the feed sits ahead of the comparison.
    {
        let other = number_at_path(&f.disk().join("notes"));
        let _fed = move_hooks::feed_number(f.root(), "", other);
        let stood = Observed::root_stands(&f.workspace);
        assert!(
            matches!(stood, Err(ChanError::WorkspaceRootMissing(_))),
            "another number at the root's path: {stood:?}"
        );
    }
    let stood = Observed::root_stands(&f.workspace);
    assert!(stood.is_ok(), "once the feed ended: {stood:?}");

    // A renumbering armed before a workspace opens is in the number that
    // workspace keeps of its root, as in every later read.
    const DELTA: u64 = 0x100;
    let unshifted = number_at_path(&f.disk().join(FILE));
    let (f, renumbered) = f.reopen(|root| move_hooks::renumber(root, DELTA));
    let stood = Observed::root_stands(&f.workspace);
    assert!(stood.is_ok(), "opened under a renumbering: {stood:?}");
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "observed under a renumbering");
    #[cfg(unix)]
    {
        let (device, inode) = parts(unshifted);
        let (device, inode): (u64, u64) = (device.parse().unwrap(), inode.parse().unwrap());
        assert_eq!(
            observed.number(),
            Some(move_hooks::number_unix(device + DELTA, inode)),
            "the file's device carries the renumbering"
        );
        // The renumbering ends: the root's fresh number no longer carries
        // what the kept one does.
        drop(observed);
        drop(renumbered);
        let stood = Observed::root_stands(&f.workspace);
        assert!(
            matches!(stood, Err(ChanError::WorkspaceRootMissing(_))),
            "a kept number that carries a renumbering the fresh one lacks: {stood:?}"
        );
    }
    #[cfg(not(unix))]
    {
        assert_eq!(observed.number(), Some(unshifted), "no device to move");
        drop(renumbered);
    }

    // The root moved aside and another directory at its path.
    #[cfg(unix)]
    {
        let f = fixture();
        let _aside = replace_root(f.disk());
        let stood = Observed::root_stands(&f.workspace);
        assert!(
            matches!(stood, Err(ChanError::WorkspaceRootMissing(_))),
            "another directory at the root's path: {stood:?}"
        );
    }
}

/// What an observation answers for a tree nothing interferes with.
fn arm_plain_answers() {
    let f = fixture();
    let disk = f.disk();
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "the fixture's file");
    assert_eq!(observed.bytes(), Some(TEXT.as_bytes()));
    let number = number_at_path(&disk.join(FILE));
    assert_eq!(observed.number(), Some(number));
    let read = kept(&observed);
    assert_eq!(
        FileNumber::of_handle(&read.file).unwrap(),
        number,
        "the handle kept"
    );
    assert_eq!(read.id.len(), TEXT.len() as u64, "the identity kept");
    assert_eq!(read.stat.size, TEXT.len() as u64);
    assert_eq!(read.sha256, <[u8; 32]>::from(Sha256::digest(TEXT)));

    // The file read is its own evidence, and no other file's.
    let evidence = observed.evidence().unwrap();
    assert_eq!(
        (evidence.size(), evidence.sha256(), evidence.version()),
        (TEXT.len() as u64, read.sha256, None)
    );
    assert_eq!(observed.against(&evidence), Proof::Proved, "its own image");
    std::fs::write(disk.join("notes/b.md"), TEXT).unwrap();
    let beside = f.observe("notes/b.md");
    assert_eq!(
        beside.against(&evidence),
        Proof::Unproved(Unproved::Identity),
        "another file with the same bytes"
    );
    drop(observed);
    std::fs::write(disk.join(FILE), "alpha and more\n").unwrap();
    assert_eq!(
        f.observe(FILE).against(&evidence),
        Proof::Unproved(Unproved::Bytes),
        "the same file with other bytes"
    );
    std::fs::write(disk.join(FILE), "omega\n").unwrap();
    assert_eq!(
        f.observe(FILE).against(&evidence),
        Proof::Unproved(Unproved::Bytes),
        "the same file with other bytes of the same length"
    );

    // Paths at the root and deep under it.
    std::fs::write(disk.join("top.md"), TEXT).unwrap();
    std::fs::create_dir_all(disk.join("a/b/c")).unwrap();
    std::fs::write(disk.join("a/b/c/d.md"), TEXT).unwrap();
    assert_saw(&f.observe("top.md"), Saw::Read, "a file at the root");
    assert_saw(
        &f.observe("a/b/c/d.md"),
        Saw::Read,
        "a file three folders deep",
    );
    assert_saw(
        &f.observe("/a/./b/c/d.md"),
        Saw::Read,
        "a path to canonicalize",
    );

    // What is not there, in each spelling and kind.
    let unproved = Saw::Unproved;
    assert_saw(
        &f.observe("notes/none.md"),
        unproved(Unproved::Absent),
        "no file",
    );
    assert_saw(
        &f.observe("none/a.md"),
        unproved(Unproved::Absent),
        "no folder",
    );
    assert_saw(
        &f.observe("a/none/c/d.md"),
        unproved(Unproved::Absent),
        "no folder midway",
    );
    assert_saw(
        &f.observe("notes/A.md"),
        unproved(Unproved::Spelling),
        "a file in another case",
    );
    assert_saw(
        &f.observe("Notes/a.md"),
        unproved(Unproved::Spelling),
        "a folder in another case",
    );
    assert_saw(
        &f.observe("a/B/c/d.md"),
        unproved(Unproved::Spelling),
        "a folder midway in another case",
    );
    assert_saw(
        &f.observe("notes"),
        unproved(Unproved::Kind),
        "a folder where a file is asked",
    );
    assert_saw(
        &f.observe("top.md/a.md"),
        unproved(Unproved::Kind),
        "a file where a folder is asked",
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("a.md", disk.join("notes/link.md")).unwrap();
        std::os::unix::fs::symlink("notes", disk.join("alias")).unwrap();
        assert_saw(
            &f.observe("notes/link.md"),
            unproved(Unproved::Kind),
            "a link to the file",
        );
        assert_saw(
            &f.observe("alias/a.md"),
            unproved(Unproved::Kind),
            "a link to its folder",
        );
    }
    let fault = Saw::Unobserved(Unobserved::Fault);
    assert_saw(&f.observe(""), fault, "an empty path");
    assert_saw(&f.observe("../a.md"), fault, "a path that leaves the root");

    // What a look does not read is the file's own answer; an open that is
    // refused is a step that failed, whatever the file's length.
    let past = crate::workspace::RECOVERY_RECORD_LIMIT + 1;
    std::fs::write(disk.join("notes/blob.bin"), [0u8, 159, 146, 150]).unwrap();
    let big = std::fs::File::create(disk.join("notes/big.md")).unwrap();
    big.set_len(past).unwrap();
    drop(big);
    assert_saw(
        &f.observe("notes/blob.bin"),
        unproved(Unproved::CannotBeRead),
        "not text",
    );
    assert_saw(
        &f.observe("notes/big.md"),
        unproved(Unproved::CannotBeRead),
        "over the bound",
    );
    #[cfg(unix)]
    if !rustix::process::geteuid().is_root() {
        use std::os::unix::fs::PermissionsExt as _;
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(disk.join("notes/big.md"), closed.clone()).unwrap();
        std::fs::set_permissions(disk.join("notes/b.md"), closed).unwrap();
        assert_saw(
            &f.observe("notes/big.md"),
            fault,
            "a long file that cannot be opened",
        );
        assert_saw(
            &f.observe("notes/b.md"),
            fault,
            "a file that cannot be opened",
        );
    }

    // An observation that read no file has none to judge.
    let none = f.observe("notes/none.md");
    assert!(none.judgment().is_err(), "a judgment of nothing");
    assert_eq!((none.number(), none.bytes()), (None, None));
    assert!(none.evidence().is_none());
    assert_eq!(none.against(&evidence), Proof::Unproved(Unproved::Absent));
}

/// An observation keeps the one handle its file was read through and no
/// handle of a directory, so a folder above the file renames at once.
fn arm_handles_kept() {
    let f = fixture();
    #[cfg(target_os = "linux")]
    let (canonical, before) = {
        let canonical = f.disk().canonicalize().unwrap();
        let before = held_under(&canonical);
        (canonical, before)
    };
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "a file read");
    #[cfg(target_os = "linux")]
    {
        let mut with_file = before.clone();
        with_file.push(canonical.join(FILE));
        with_file.sort();
        assert_eq!(
            held_under(&canonical),
            with_file,
            "one handle more, the file's"
        );
    }
    drop(observed);
    #[cfg(target_os = "linux")]
    assert_eq!(
        held_under(&canonical),
        before,
        "no handle once it is dropped"
    );

    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "before a rename above the file");
    let (notes, moved) = (f.disk().join("notes"), f.disk().join("moved"));
    let renamed = std::fs::rename(&notes, &moved);
    assert!(renamed.is_ok(), "with the observation alive: {renamed:?}");
    drop(observed);
    let renamed = std::fs::rename(&moved, &notes);
    assert!(renamed.is_ok(), "with the observation dropped: {renamed:?}");
}

/// The root renamed aside between the read and the second walk, and a tree
/// of the same names made at its path.
#[cfg(unix)]
fn arm_root_replaced_while_observed() {
    let f = fixture();
    let disk = f.disk().to_path_buf();
    let aside = Arc::new(Mutex::new(None));
    let keep = Arc::clone(&aside);
    let observing = at_reach(f.root(), Point::ObserveRewalk, 1, move || {
        *keep.lock().unwrap() = Some(replace_root(&disk));
        std::fs::create_dir(disk.join("notes")).unwrap();
        std::fs::write(disk.join(FILE), TEXT).unwrap();
    });
    let observed = f.observe(FILE);
    drop(observing);
    assert!(aside.lock().unwrap().is_some(), "the root was replaced");
    assert_saw(
        &observed,
        Saw::Unobserved(Unobserved::Changed),
        "the root replaced at its path",
    );
}

/// A folder on the way, and separately the file itself, outside the root's
/// volume.
fn arm_other_domains() {
    let f = fixture();
    let domain = root_domain(&f);
    {
        let _folder = move_hooks::feed_domain(f.root(), "notes", elsewhere(&domain));
        assert_saw(
            &f.observe(FILE),
            Saw::Unproved(Unproved::Domain),
            "a folder on the way on another volume",
        );
    }
    {
        let _folder = move_hooks::feed_domain(f.root(), "notes", domain.clone());
        let _file = move_hooks::feed_domain(f.root(), FILE, elsewhere(&domain));
        assert_saw(
            &f.observe(FILE),
            Saw::Unproved(Unproved::Domain),
            "the file itself on another volume",
        );
    }
    {
        let _folder = move_hooks::feed_domain(f.root(), "notes", domain.clone());
        let _file = move_hooks::feed_domain(f.root(), FILE, domain.clone());
        assert_saw(
            &f.observe(FILE),
            Saw::Read,
            "every read fed the root's volume",
        );
    }
    // A volume no record can name: the file is read, and its image is of no
    // root, so nothing proves it.
    {
        let mut unnamed = domain.clone();
        match &mut unnamed {
            RawDomain::Linux { magic, .. } => *magic = 0x0102_1994,
            RawDomain::Mac { fs_type, .. } => *fs_type = "hfs".to_string(),
            RawDomain::Windows { fs_name, .. } => *fs_name = "FAT32".to_string(),
            RawDomain::Other => panic!("this platform reads no volume to rename"),
        }
        assert_eq!(label(&unnamed), None);
        let _fed =
            ["", "notes", FILE].map(|rel| move_hooks::feed_domain(f.root(), rel, unnamed.clone()));
        let observed = f.observe(FILE);
        assert_saw(&observed, Saw::Read, "on a volume no record names");
        let evidence = observed.evidence().unwrap();
        assert_eq!(evidence.root, None, "an image of no root");
        assert_eq!(
            observed.against(&evidence),
            Proof::Unproved(Unproved::Identity),
            "an image of no root proves nothing"
        );
    }
}

/// A step that fails is no observation, whichever step it is.
fn arm_faults() {
    let f = fixture();
    let fault = Saw::Unobserved(Unobserved::Fault);
    let steps = [
        ("notes", Point::ObserveList, 1, "the listing of the root"),
        (
            FILE,
            Point::ObserveList,
            1,
            "the listing of the file's folder",
        ),
        ("notes", Point::NumberRead, 1, "a folder's number"),
        (FILE, Point::NumberRead, 1, "the file's number by its name"),
        (
            FILE,
            Point::NumberRead,
            2,
            "the file's number by its handle",
        ),
        ("", Point::DomainRead, 1, "the root's volume"),
        ("notes", Point::DomainRead, 1, "a folder's volume"),
        (FILE, Point::DomainRead, 1, "the file's volume"),
        (FILE, Point::ObserveOpen, 1, "the file's open"),
        (FILE, Point::ObserveRead, 1, "the file's read"),
        (FILE, Point::ObserveRewalk, 1, "the second walk"),
        ("notes", Point::ObserveList, 3, "the second walk's listing"),
        (
            "notes",
            Point::NumberRead,
            4,
            "a folder's number on the second walk",
        ),
        (
            "notes",
            Point::NumberRead,
            5,
            "the file's number on the second walk",
        ),
        ("", Point::ObserveRootCheck, 1, "the root's first check"),
        ("", Point::ObserveRootCheck, 2, "the root's last check"),
        (
            "notes",
            Point::DomainRead,
            3,
            "a folder's volume on the second walk",
        ),
        (
            FILE,
            Point::DomainRead,
            2,
            "the file's volume on the second walk",
        ),
        (
            "",
            Point::DomainRead,
            6,
            "the root's volume on the second walk",
        ),
    ];
    for (item, point, nth, arm) in steps {
        let _failing = move_hooks::fail_at(f.root(), item, point, nth);
        assert_saw(&f.observe(FILE), fault, arm);
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        let _failing = move_hooks::fail_at(f.root(), "notes", Point::ObserveOpenDir, 1);
        assert_saw(&f.observe(FILE), fault, "the open of a folder to list it");
    }
    assert_saw(&f.observe(FILE), Saw::Read, "with nothing failing");

    // A folder this user may search and not read cannot be listed.
    #[cfg(unix)]
    if !rustix::process::geteuid().is_root() {
        use std::os::unix::fs::PermissionsExt as _;
        let notes = f.disk().join("notes");
        std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o311)).unwrap();
        let observed = f.observe(FILE);
        std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_saw(
            &observed,
            fault,
            "a folder that may be searched and not read",
        );
    }
}

/// The move records these arms seed, by the id each is named for.
const VOUCHED: &str = "0a0b0c0d0e0f00010203040506070809";
const STRAY: &str = "1a1b1c1d1e1f10111213141516171819";
const OTHER_ROOT: &str = "2a2b2c2d2e2f20212223242526272829";
const UNNAMED: &str = "3a3b3c3d3e3f30313233343536373839";

/// A device that moved across a restart proves as before; a record never
/// proves by a device of its own.
fn arm_renumbering() {
    let f = fixture();
    let domain = root_domain(&f);
    let root = f.workspace.fs.root_number().unwrap();
    let file = number_at_path(&f.disk().join(FILE));
    let folder = number_at_path(&f.disk().join("notes"));
    let (device, id) = parts(file);
    let (_, root_id) = parts(root);
    let own = identity(&domain, root, file);
    let dev = stamp_device(&domain, &device, 0);
    seed(&f, VOUCHED, &done(VOUCHED, &own, &dev, &id, &root_id));
    // A record written under a root that was another directory.
    let other = identity(&domain, folder, file);
    seed(
        &f,
        OTHER_ROOT,
        &done(OTHER_ROOT, &other, &dev, &id, &root_id),
    );
    // A record that names no volume, where the shape lets one be written.
    let unnamed = own.contains(r#""uuid":null"#).then(|| {
        let volume = own.find(r#""volume":"#).unwrap();
        let subvol = own.find(r#","subvol""#).unwrap();
        let record = format!(
            r#"{}"volume":{{"fsid":null,"uuid":null}}{}"#,
            &own[..volume],
            &own[subvol..]
        );
        seed(&f, UNNAMED, &done(UNNAMED, &record, &dev, &id, &root_id));
    });
    // A record whose file is not on the device of its own root.
    #[cfg(unix)]
    {
        let off = stamp_device(&domain, &device, 1);
        seed(&f, STRAY, &done(STRAY, &own, &off, &id, &root_id));
    }

    let (f, _renumbered) = f.reopen(|root| move_hooks::renumber(root, 0x1000));
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "under a renumbering");
    let vouched = landed(&f, VOUCHED);
    assert_eq!(
        (vouched.size(), vouched.version()),
        (TEXT.len() as u64, Some(7))
    );
    assert_eq!(
        observed.against(&vouched),
        Proof::Proved,
        "a record written before the devices moved"
    );
    assert_eq!(
        observed.against(&landed(&f, OTHER_ROOT)),
        Proof::Unproved(Unproved::Identity),
        "a record of another root"
    );
    #[cfg(unix)]
    assert_eq!(
        observed.against(&landed(&f, STRAY)),
        Proof::Unproved(Unproved::Identity),
        "a record whose file is off its root's device"
    );
    if unnamed.is_some() {
        let image = landed(&f, UNNAMED);
        assert_eq!(image.root, None, "a record that names no volume");
        assert_eq!(
            observed.against(&image),
            Proof::Unproved(Unproved::Identity),
            "a record that names no volume"
        );
    }
    drop(observed);
    std::fs::write(f.disk().join(FILE), "omega\n").unwrap();
    assert_eq!(
        f.observe(FILE).against(&vouched),
        Proof::Unproved(Unproved::Bytes),
        "the recorded file with other bytes"
    );
}

/// The rules a recorded root and a recorded stamp are matched by, on
/// literal values of each shape.
fn arm_recorded_roots_and_stamps() {
    let linux = |dev: u64| RawDomain::Linux {
        magic: 0xEF53,
        fsid: [7, 9],
        mount_id: Some(3),
        subvol: None,
        dev,
        ino: 2,
    };
    let recorded = RootFields {
        fs: "ext4".to_string(),
        root_id: "2".to_string(),
        volume: RootVolume::Fsid([7, 9]),
        subvol: None,
    };
    let number = move_hooks::number_unix;
    assert!(root_matches(&recorded, &linux(40), &number(40, 2)));
    assert!(
        root_matches(&recorded, &linux(99), &number(99, 2)),
        "a root whose device moved"
    );
    let but = |change: fn(&mut RootFields)| {
        let mut other = recorded.clone();
        change(&mut other);
        other
    };
    let others = [
        ("the filesystem", but(|root| root.fs = "btrfs".to_string())),
        (
            "the root's inode",
            but(|root| root.root_id = "3".to_string()),
        ),
        (
            "the words of the fsid",
            but(|root| root.volume = RootVolume::Fsid([9, 7])),
        ),
        ("a subvolume", but(|root| root.subvol = Some(5))),
    ];
    for (what, other) in &others {
        assert!(!root_matches(other, &linux(40), &number(40, 2)), "{what}");
    }
    let unnamed = RawDomain::Linux {
        magic: 0x0102_1994,
        fsid: [7, 9],
        mount_id: Some(3),
        subvol: None,
        dev: 40,
        ino: 2,
    };
    assert!(
        !root_matches(&recorded, &unnamed, &number(40, 2)),
        "a filesystem no record names"
    );

    let stamp = Stamp {
        dev: Some(12),
        id: "77".to_string(),
    };
    let root = number(40, 2);
    assert!(
        stamp_proves(&stamp, true, &number(40, 77), &root),
        "a recorded device is not compared with a live one"
    );
    assert!(
        !stamp_proves(&stamp, false, &number(40, 77), &root),
        "off its root"
    );
    assert!(
        !stamp_proves(&stamp, true, &number(41, 77), &root),
        "off the live root"
    );
    assert!(
        !stamp_proves(&stamp, true, &number(40, 78), &root),
        "another inode"
    );
    assert!(
        !stamp_proves(
            &stamp,
            true,
            &move_hooks::number_of_id_info(40, [0; 16]),
            &root
        ),
        "a number of the other shape"
    );
}

/// Rewrite the fixture's file in place with `omega` and a newline, the
/// length it has, and put its modification time back: of the marks a look
/// compares, only its change time moves.
fn rewrite_in_place(f: &Fixture) {
    let path = f.disk().join(FILE);
    let folder =
        cap_std::fs::Dir::open_ambient_dir(f.disk().join("notes"), cap_std::ambient_authority())
            .unwrap();
    let leaf = std::ffi::OsStr::new("a.md");
    let judged = file_at(&folder, leaf).unwrap().unwrap();
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    // A coarse clock can stamp a write with the change time the file had,
    // so the write is repeated until the change time moves.
    let bound = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let handle = std::fs::File::options().write(true).open(&path).unwrap();
        std::io::Write::write_all(&mut &handle, b"omega\n").unwrap();
        handle.set_modified(modified).unwrap();
        drop(handle);
        let now = file_at(&folder, leaf).unwrap().unwrap();
        if now.changed_mark() != judged.changed_mark() || std::time::Instant::now() >= bound {
            assert!(now.same_file_unwritten(&judged), "length and time put back");
            assert!(!now.same_file_unchanged(&judged), "the change time moved");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A judgment of an observed file refuses a write once the file was
/// rewritten in place, its length and its time put back.
fn arm_judgment_of_a_rewritten_file() {
    let f = fixture();
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "before the rewrite");
    rewrite_in_place(&f);
    assert_both_writers_conflict(&f, &observed, "omega\n", "rewritten in place");
}

/// A judgment of an observed file refuses a write once another file has
/// the name, whatever that file's bytes, length and times are, and whatever
/// an identity look says of it.
#[cfg(unix)]
fn arm_judgment_of_a_replaced_file() {
    let f = fixture();
    let path = f.disk().join(FILE);
    let folder =
        cap_std::fs::Dir::open_ambient_dir(f.disk().join("notes"), cap_std::ambient_authority())
            .unwrap();
    let leaf = std::ffi::OsStr::new("a.md");
    let first = file_at(&folder, leaf).unwrap().unwrap();
    let first_number = number_at_path(&path);

    // The file is swapped for a copy after the second walk, at the last
    // check of the root: the observation ends with the file it read.
    let swapped = path.clone();
    let observing = at_reach(f.root(), Point::ObserveRootCheck, 2, move || {
        swap_for_a_copy(&swapped);
    });
    let observed = f.observe(FILE);
    drop(observing);
    assert_saw(&observed, Saw::Read, "swapped after the second walk");
    assert_eq!(observed.number(), Some(first_number), "the file read");
    let second = file_at(&folder, leaf).unwrap().unwrap();
    assert_ne!(
        number_at_path(&path),
        first_number,
        "another file has the name"
    );
    assert_both_writers_conflict(&f, &observed, TEXT, "replaced by a copy");

    // The copy now answers the judged file's number and change time at
    // every identity look, as a file given a freed number would: only the
    // whole numbers, read at the last look, still tell the two apart.
    let _reused = crate::file_identity::reuse_hooks::arm(first, second, true, true);
    let reread = file_at(&folder, leaf).unwrap().unwrap();
    assert!(
        reread.same_file_unchanged(&first),
        "the copy reads as the judged file"
    );
    assert_both_writers_conflict(&f, &observed, TEXT, "replaced by a copy that reads alike");
}

/// Two 128-bit ids equal in their low 64 bits are two files to a record.
fn arm_ids_equal_in_their_low_half() {
    const GUID: &str = "8e1d7f2a-3b4c-4d5e-9f60-718293a4b5c6";
    const SERIAL: u64 = 2_882_400_001;
    let id = |low: u8, high: u8| {
        let mut id = [0u8; 16];
        id[0] = low;
        id[5] = 0x05;
        id[8] = high;
        id
    };
    let (root_id, folder_id, file_id, other_id) = (id(5, 0), id(6, 0), id(7, 1), id(7, 2));
    let windows = |id: [u8; 16]| RawDomain::Windows {
        fs_name: "NTFS".to_string(),
        volume_guid: Some(GUID.to_string()),
        serial: SERIAL,
        id,
    };
    let number = move_hooks::number_of_id_info;

    let f = fixture();
    let record = |entry: [u8; 16]| {
        let identity = format!(
            r#"{{"fs":"ntfs","volume_guid":"{GUID}","serial":"{SERIAL}","root_id":"{}","id":"{}"}}"#,
            hex(&root_id),
            hex(&entry)
        );
        (identity, hex(&entry))
    };
    for (name, entry) in [(VOUCHED, file_id), (STRAY, other_id)] {
        let (identity, entry) = record(entry);
        seed(
            &f,
            name,
            &done(name, &identity, "null", &entry, &hex(&root_id)),
        );
    }
    // The fixture as a Windows volume shows it, the root's own reads fed
    // before the workspace that keeps its number opens.
    let (f, _fed) = f.reopen(|root| {
        (
            move_hooks::feed_domain(root, "", windows(root_id)),
            move_hooks::feed_number(root, "", number(SERIAL, root_id)),
            move_hooks::feed_domain(root, "notes", windows(folder_id)),
            move_hooks::feed_domain(root, FILE, windows(file_id)),
            move_hooks::feed_number(root, FILE, number(SERIAL, file_id)),
        )
    });
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "under a Windows view of the volume");
    assert_eq!(observed.number(), Some(number(SERIAL, file_id)));
    assert_eq!(
        observed.against(&landed(&f, VOUCHED)),
        Proof::Proved,
        "a stamp equal in all 128 bits"
    );
    assert_eq!(
        observed.against(&landed(&f, STRAY)),
        Proof::Unproved(Unproved::Identity),
        "a stamp equal in its low 64 bits and different above"
    );
}

/// The tree changed for real between the read and the second walk.
#[cfg(unix)]
fn arm_drift_while_observed() {
    type Step = fn(&Path);
    let steps: [(&str, Step); 4] = [
        ("a folder replaced by another of its name", |disk| {
            std::fs::rename(disk.join("notes"), disk.join("gone")).unwrap();
            std::fs::create_dir(disk.join("notes")).unwrap();
            std::fs::write(disk.join(FILE), TEXT).unwrap();
        }),
        (
            "a folder replaced by another that holds the same file",
            |disk| {
                std::fs::rename(disk.join("notes"), disk.join("gone")).unwrap();
                std::fs::create_dir(disk.join("notes")).unwrap();
                std::fs::hard_link(disk.join("gone/a.md"), disk.join(FILE)).unwrap();
            },
        ),
        ("the file swapped for a copy", |disk| {
            swap_for_a_copy(&disk.join(FILE));
        }),
        ("a folder renamed to another case", |disk| {
            std::fs::rename(disk.join("notes"), disk.join("Notes")).unwrap();
        }),
    ];
    for (arm, step) in steps {
        let f = fixture();
        let disk = f.disk().to_path_buf();
        let observing = at_reach(f.root(), Point::ObserveRewalk, 1, move || step(&disk));
        let observed = f.observe(FILE);
        drop(observing);
        assert_saw(&observed, Saw::Unobserved(Unobserved::Changed), arm);
    }
}

/// A name its folder does not list is absent only where a look at the name
/// agrees: an entry there by then is two looks that disagree, and a look
/// that fails is no answer.
fn arm_created_after_its_listing() {
    const NEW: &str = "notes/new.md";
    let f = fixture();
    assert_saw(
        &f.observe(NEW),
        Saw::Unproved(Unproved::Absent),
        "a name nothing has",
    );
    {
        let _failing = move_hooks::fail_at(f.root(), NEW, Point::NumberRead, 1);
        assert_saw(
            &f.observe(NEW),
            Saw::Unobserved(Unobserved::Fault),
            "a look at an unlisted name that fails",
        );
    }
    let (root, path) = (f.root().to_path_buf(), f.disk().join(NEW));
    let looks = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&looks);
    let observing = move_hooks::observe(move |reached| {
        if reached.scope == root
            && reached.point == Point::NumberRead
            && reached.item == NEW
            && count.fetch_add(1, Ordering::SeqCst) == 0
        {
            std::fs::write(&path, TEXT).unwrap();
        }
        Ok(())
    });
    let observed = f.observe(NEW);
    drop(observing);
    assert_saw(
        &observed,
        Saw::Unobserved(Unobserved::Fault),
        "a name created after its folder was listed",
    );
    assert_eq!(
        looks.load(Ordering::SeqCst),
        1,
        "the name was looked at once"
    );
    assert_saw(&f.observe(NEW), Saw::Read, "once the file is there");
}

/// A folder the walk passed is renamed away before its own folder is
/// listed for it: the walk found it and the listing holds it in no
/// spelling, which is two looks that disagree and not absence.
#[cfg(unix)]
fn arm_folder_renamed_before_its_listing() {
    let f = fixture();
    let (root, disk) = (f.root().to_path_buf(), f.disk().to_path_buf());
    let listings = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&listings);
    let observing = move_hooks::observe(move |reached| {
        if reached.scope == root
            && reached.point == Point::ObserveList
            && reached.item == "notes"
            && count.fetch_add(1, Ordering::SeqCst) == 0
        {
            std::fs::rename(disk.join("notes"), disk.join("gone")).unwrap();
        }
        Ok(())
    });
    let observed = f.observe(FILE);
    drop(observing);
    assert_saw(
        &observed,
        Saw::Unobserved(Unobserved::Fault),
        "a folder renamed away between its pass and its listing",
    );
    assert_eq!(
        listings.load(Ordering::SeqCst),
        1,
        "the folder was listed for once"
    );
    assert!(
        f.disk().join("gone").join("a.md").exists(),
        "the folder was renamed"
    );
    assert_saw(
        &f.observe(FILE),
        Saw::Unproved(Unproved::Absent),
        "observed afresh once the folder is gone",
    );
}

/// The file swapped for a copy between the look at its name and its open:
/// the bytes read are not those of the file the name was seen to hold, and
/// that is found before the second walk.
#[cfg(unix)]
fn arm_swapped_before_its_open() {
    let f = fixture();
    let path = f.disk().join(FILE);
    let observing = at_reach(f.root(), Point::ObserveOpen, 1, move || {
        swap_for_a_copy(&path)
    });
    let observed = f.observe(FILE);
    drop(observing);
    assert_saw(
        &observed,
        Saw::Unobserved(Unobserved::Fault),
        "swapped between its look and its open",
    );
}

/// The second walk reads another number than the first, for a folder and
/// for the file: the drift a platform that refuses a rename under an open
/// handle cannot make for real.
fn arm_injected_drift() {
    for (arm, item) in [
        ("a folder that answers another number", "notes"),
        ("a file that answers another number", FILE),
    ] {
        let f = fixture();
        std::fs::write(f.disk().join("other.md"), TEXT).unwrap();
        let other = number_at_path(&f.disk().join("other.md"));
        let root = f.root().to_path_buf();
        let fed = Arc::new(Mutex::new(None));
        let keep = Arc::clone(&fed);
        let observing = at_reach(f.root(), Point::ObserveRewalk, 1, move || {
            *keep.lock().unwrap() = Some(move_hooks::feed_number(&root, item, other));
        });
        let observed = f.observe(FILE);
        drop(observing);
        assert!(fed.lock().unwrap().is_some(), "{arm}: the number was fed");
        assert_saw(&observed, Saw::Unobserved(Unobserved::Changed), arm);
    }
}

/// The tree changed for real after an observation was dropped, and is
/// observed afresh.
fn arm_drift_between_observations() {
    // A folder renamed away: nothing at the old path.
    let f = fixture();
    drop(f.observe(FILE));
    std::fs::rename(f.disk().join("notes"), f.disk().join("gone")).unwrap();
    assert_saw(
        &f.observe(FILE),
        Saw::Unproved(Unproved::Absent),
        "a folder renamed away",
    );

    // The file swapped for a copy: another file than the vouched one.
    let f = fixture();
    let observed = f.observe(FILE);
    let vouched = observed.evidence().unwrap();
    assert_eq!(observed.against(&vouched), Proof::Proved, "before the swap");
    drop(observed);
    swap_for_a_copy(&f.disk().join(FILE));
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "the copy");
    assert_eq!(
        observed.against(&vouched),
        Proof::Unproved(Unproved::Identity),
        "the file swapped for a copy"
    );

    // A folder renamed to another case of its name.
    let f = fixture();
    drop(f.observe(FILE));
    let aside = f.disk().join("notes.aside");
    std::fs::rename(f.disk().join("notes"), &aside).unwrap();
    std::fs::rename(&aside, f.disk().join("Notes")).unwrap();
    assert_saw(
        &f.observe(FILE),
        Saw::Unproved(Unproved::Spelling),
        "a folder renamed to another case",
    );
}

#[test]
fn observations_walk_the_live_domain_and_recheck_the_registered_root() {
    arm_plain_answers();
    arm_handles_kept();
    #[cfg(unix)]
    arm_root_replaced_while_observed();
    arm_other_domains();
    arm_faults();
    arm_renumbering();
    arm_recorded_roots_and_stamps();
    arm_judgment_of_a_rewritten_file();
    #[cfg(unix)]
    arm_judgment_of_a_replaced_file();
    arm_ids_equal_in_their_low_half();
    arm_created_after_its_listing();
    #[cfg(unix)]
    arm_folder_renamed_before_its_listing();
    #[cfg(unix)]
    arm_swapped_before_its_open();
    #[cfg(unix)]
    arm_drift_while_observed();
    arm_injected_drift();
    arm_drift_between_observations();
}

/// What an observation of the fixture's file answers when, from its second
/// walk on, every read of where `item` lives answers `domain`.
fn saw_with_a_volume_fed_for_the_second_walk(
    f: &Fixture,
    item: &'static str,
    domain: RawDomain,
) -> Saw {
    let root = f.root().to_path_buf();
    let fed = Arc::new(Mutex::new(None));
    let keep = Arc::clone(&fed);
    let observing = at_reach(f.root(), Point::ObserveRewalk, 1, move || {
        *keep.lock().unwrap() = Some(move_hooks::feed_domain(&root, item, domain.clone()));
    });
    let observed = f.observe(FILE);
    drop(observing);
    assert!(
        fed.lock().unwrap().is_some(),
        "the volume of `{item}` was fed between the walks"
    );
    saw(&observed)
}

/// Both walks of an observation read where each entry on the way lives: the
/// folders, the file and the root. The second walk reads each again and
/// holds it to the root's volume as the first walk read it. A mount put
/// over a folder or over the file between the walks leaves the entry its
/// device and inode and changes the mount its name leads through; the root
/// is read through the handle both walks start at, whose volume can only
/// answer differently. Each is a change.
#[test]
fn both_walks_of_an_observation_prove_the_live_domain() {
    type Own = fn(&Fixture) -> RawDomain;
    let arms: [(&str, &'static str, Own); 3] = [
        ("a folder on the way", "notes", |f| {
            let folder = cap_std::fs::Dir::open_ambient_dir(
                f.disk().join("notes"),
                cap_std::ambient_authority(),
            )
            .unwrap();
            f.workspace.fs.domain_at("notes", &folder).unwrap()
        }),
        ("the file", FILE, |f| {
            let file = std::fs::File::open(f.disk().join(FILE)).unwrap();
            f.workspace.fs.domain_at(FILE, &file).unwrap()
        }),
        ("the root", "", root_domain),
    ];
    let mut unmoved = Vec::new();
    let mut moved = Vec::new();
    for (arm, item, own) in arms {
        let f = fixture();
        let own = own(&f);
        let fed_its_own = saw_with_a_volume_fed_for_the_second_walk(&f, item, own.clone());
        unmoved.push((arm, fed_its_own));
        let fed_another_mount =
            saw_with_a_volume_fed_for_the_second_walk(&f, item, elsewhere(&own));
        moved.push((arm, fed_another_mount));
    }
    assert_eq!(
        unmoved,
        [
            ("a folder on the way", Saw::Read),
            ("the file", Saw::Read),
            ("the root", Saw::Read),
        ],
        "each entry's own read, answered again on the second walk"
    );
    let changed = Saw::Unobserved(Unobserved::Changed);
    assert_eq!(
        moved,
        [
            ("a folder on the way", changed),
            ("the file", changed),
            ("the root", changed),
        ],
        "each entry's volume answering another mount on the second walk"
    );
}

/// A folder on the way that is not there is answered absent only where its
/// own folder does not list its name and a look at the name, made after
/// that listing, finds nothing either: the rule of a file's own name, held
/// at whichever name the walk ends at. An entry the look finds that the
/// listing did not show, as a name the volume holds equal to another
/// spelling of it gives, is two looks that disagree, and a look that fails
/// is no answer.
#[test]
fn a_missing_folder_is_absent_only_where_a_look_agrees_with_its_listing() {
    const GONE: &str = "notes/gone";
    const UNDER: &str = "notes/gone/a.md";

    /// What an observation of the file under the missing folder answers,
    /// and how many times the folder's name was looked at; `step` runs
    /// just before the first look.
    fn observed(f: &Fixture, step: impl Fn() + Send + Sync + 'static) -> (Saw, usize) {
        let root = f.root().to_path_buf();
        let looks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&looks);
        let observing = move_hooks::observe(move |reached| {
            if reached.scope == root
                && reached.point == Point::NumberRead
                && reached.item == GONE
                && count.fetch_add(1, Ordering::SeqCst) == 0
            {
                step();
            }
            Ok(())
        });
        let observed = f.observe(UNDER);
        drop(observing);
        (saw(&observed), looks.load(Ordering::SeqCst))
    }

    let f = fixture();
    let nothing_there = observed(&f, || {});
    let look_fails = {
        let _failing = move_hooks::fail_at(f.root(), GONE, Point::NumberRead, 1);
        observed(&f, || {})
    };
    // The listing is over when the look is reached: a folder made here is
    // what a look finds and its listing did not show.
    let made_after_the_listing = {
        let folder = f.disk().join(GONE);
        observed(&f, move || std::fs::create_dir(&folder).unwrap())
    };
    assert_eq!(
        [nothing_there, look_fails, made_after_the_listing],
        [
            (Saw::Unproved(Unproved::Absent), 1),
            (Saw::Unobserved(Unobserved::Fault), 1),
            (Saw::Unobserved(Unobserved::Fault), 1),
        ],
        "a folder nothing has, a look at its name that fails, and a folder made after its \
         name was listed for: each answer, with the looks at the name"
    );
    assert!(f.disk().join(GONE).is_dir(), "the folder was made");
    assert_saw(
        &f.observe(UNDER),
        Saw::Unproved(Unproved::Absent),
        "observed afresh once the folder is there and holds nothing",
    );

    // Made after the walk found nothing at the name and before the name's
    // folder is listed: a volume that tells spellings apart lists it.
    let f = fixture();
    let (root, folder) = (f.root().to_path_buf(), f.disk().join(GONE));
    let listings = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&listings);
    let observing = move_hooks::observe(move |reached| {
        if reached.scope == root
            && reached.point == Point::ObserveList
            && reached.item == GONE
            && count.fetch_add(1, Ordering::SeqCst) == 0
        {
            std::fs::create_dir(&folder).unwrap();
        }
        Ok(())
    });
    let observed_listed = f.observe(UNDER);
    drop(observing);
    assert_saw(
        &observed_listed,
        Saw::Unobserved(Unobserved::Fault),
        "a folder made between the walk and the listing of its name",
    );
    assert_eq!(
        listings.load(Ordering::SeqCst),
        1,
        "the missing folder's name was listed for once"
    );
}

/// The seam every number read ends in answers for the scope open on its own
/// thread: a number fed for that root and path, else the read with the
/// root's renumbering, and the read itself where no scope is open.
#[test]
fn a_number_read_is_answered_for_the_scope_open_on_its_thread() {
    use crate::move_hooks::{number_of_id_info, number_unix, scoped, seen_number};

    let dir = tempfile::tempdir().unwrap();
    let (root, other) = (dir.path().join("one"), dir.path().join("two"));
    let read = number_unix(5, 9);
    let fed = move_hooks::feed_number(&root, "a", number_unix(1, 1));
    let renumbered = move_hooks::renumber(&root, 100);
    assert_eq!(seen_number(read), read, "no scope open");
    {
        let _outer = scoped(&root, "a");
        assert_eq!(seen_number(read), number_unix(1, 1), "a fed path");
        {
            let _inner = scoped(&root, "b");
            assert_eq!(seen_number(read), number_unix(105, 9), "a path fed nothing");
            let wide = number_of_id_info(5, [9; 16]);
            assert_eq!(seen_number(wide), wide, "no device to move in a 128-bit id");
            {
                let _beside = scoped(&other, "a");
                assert_eq!(seen_number(read), read, "another root");
            }
            assert_eq!(
                seen_number(read),
                number_unix(105, 9),
                "the scope before it"
            );
            std::thread::scope(|threads| {
                let seen = threads.spawn(|| seen_number(read)).join().unwrap();
                assert_eq!(seen, read, "a thread with no scope of its own");
            });
        }
        assert_eq!(
            seen_number(read),
            number_unix(1, 1),
            "the outer scope again"
        );
        let newer = move_hooks::feed_number(&root, "a", number_unix(2, 2));
        assert_eq!(seen_number(read), number_unix(2, 2), "the newest feed");
        drop(newer);
        assert_eq!(seen_number(read), number_unix(1, 1), "the feed before it");
        drop(fed);
        assert_eq!(
            seen_number(read),
            number_unix(105, 9),
            "once the feed ended"
        );
        let more = move_hooks::renumber(&root, 1000);
        assert_eq!(
            seen_number(read),
            number_unix(1005, 9),
            "the newest renumbering"
        );
        drop(more);
        drop(renumbered);
        assert_eq!(seen_number(read), read, "once the renumbering ended");
    }

    // A guard dropped before one opened after it ends both scopes.
    {
        let _fed = move_hooks::feed_number(&root, "a", number_unix(1, 1));
        let _fed_inner = move_hooks::feed_number(&root, "b", number_unix(3, 3));
        let outer = scoped(&root, "a");
        let inner = scoped(&root, "b");
        assert_eq!(seen_number(read), number_unix(3, 3), "the inner scope");
        drop(outer);
        assert_eq!(seen_number(read), read, "the outer guard dropped first");
        drop(inner);
        assert_eq!(seen_number(read), read, "then the inner one");
        let _again = scoped(&root, "a");
        assert_eq!(
            seen_number(read),
            number_unix(1, 1),
            "a scope opened after both"
        );
    }

    // A volume read carries the renumbering in its device alone.
    let linux = |dev: u64| RawDomain::Linux {
        magic: 0xEF53,
        fsid: [7, 9],
        mount_id: Some(3),
        subvol: None,
        dev,
        ino: 2,
    };
    let windows = RawDomain::Windows {
        fs_name: "NTFS".to_string(),
        volume_guid: None,
        serial: 40,
        id: [0; 16],
    };
    let _renumbered = move_hooks::renumber(&root, 100);
    assert_eq!(move_hooks::relabelled(&root, linux(40)), linux(140));
    assert_eq!(
        move_hooks::relabelled(&other, linux(40)),
        linux(40),
        "another root"
    );
    assert_eq!(move_hooks::relabelled(&root, windows.clone()), windows);
}

/// One numbered write of `rel` by `writer`, guarded by `judgment`. The
/// staged writer stages another body first, which the publication replaces.
fn write_numbered(
    workspace: &Workspace,
    writer: Writer,
    rel: &str,
    judgment: FileJudgment,
    text: &str,
) -> std::result::Result<PublishedFile, WriteFailure> {
    match writer {
        Writer::Whole => Landed::write_judged(workspace, rel, judgment, text),
        Writer::Staged => {
            let staged = workspace
                .stage_atomic_stream(rel, AtomicWriteKind::Text, |sink| {
                    sink.write_chunk(b"staged\n")
                })
                .unwrap();
            Landed::publish_staged(workspace, staged, judgment, text)
        }
    }
}

/// The judgment of the fixture's file as an observation made now read it.
/// The observation is dropped, so the judgment alone still holds the file.
fn judged(f: &Fixture, arm: &str) -> FileJudgment {
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, arm);
    observed.judgment().unwrap()
}

/// What a numbered write that must have published answered.
#[track_caller]
fn assert_published(
    wrote: std::result::Result<PublishedFile, WriteFailure>,
    arm: &str,
) -> PublishedFile {
    match wrote {
        Ok(published) => published,
        Err(failure) => panic!("{arm}: the write failed: {failure:?}"),
    }
}

/// A numbered write that must have refused as a conflict that published
/// nothing.
#[track_caller]
fn assert_conflict(wrote: std::result::Result<PublishedFile, WriteFailure>, arm: &str) {
    assert!(
        matches!(
            wrote,
            Err(WriteFailure {
                error: ChanError::WriteConflict { .. },
                published: Published::No,
            })
        ),
        "{arm}: {wrote:?}"
    );
}

/// The points of a numbered publication `log` recorded, in sequence.
fn pin_points(log: &move_hooks::Log) -> Vec<(Point, String)> {
    let mut entries = log.entries();
    entries.retain(|(point, _)| {
        matches!(
            point,
            Point::PinOpen | Point::PinNumber | Point::NumberedCompare
        )
    });
    entries
}

/// `points`, each reached for the fixture's file.
fn for_the_file(points: &[Point]) -> Vec<(Point, String)> {
    points
        .iter()
        .map(|point| (*point, FILE.to_string()))
        .collect()
}

/// The names `folder` lists that a writer's temporary has.
fn temporaries(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| fs_ops::is_atomic_write_temp_name(name))
        .collect();
    names.sort();
    names
}

/// A numbered write answers the number of the file it published and the
/// stat its writer answers, and reaches each of its points once, for the
/// file's path. A number is answered only by a publication whose pin was
/// taken and whose rename went through with the pin held, so this is also
/// what shows, where no descriptor can be listed, that the held pin refuses
/// no rename.
fn arm_numbered_writes_answer_their_file() {
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("{writer:?}");
        let f = fixture();
        let path = f.disk().join(FILE);
        let replaced = number_at_path(&path);
        let judgment = judged(&f, &arm);
        let log = move_hooks::log(&[f.root()]);
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
        let reached = pin_points(&log);
        drop(log);
        let published = assert_published(wrote, &arm);
        assert_eq!(
            published.number(),
            Some(number_at_path(&path)),
            "{arm}: the number of the file at the name"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!(
                published.number(),
                Some(move_hooks::number_unix(meta.dev(), meta.ino())),
                "{arm}: the device and inode a plain look at the name reads"
            );
        }
        assert_ne!(
            published.number(),
            Some(replaced),
            "{arm}: not the replaced file's number"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh\n", "{arm}");
        assert_eq!(
            published.stat(),
            &f.workspace.stat(FILE).unwrap(),
            "{arm}: the stat by the name after the write"
        );
        assert_eq!(published.stat().size, "fresh\n".len() as u64, "{arm}");
        assert_eq!(
            reached,
            for_the_file(&[Point::PinOpen, Point::PinNumber, Point::NumberedCompare]),
            "{arm}: the points of the pin"
        );
        assert_eq!(
            temporaries(&f.disk().join("notes")),
            Vec::<String>::new(),
            "{arm}"
        );
    }
}

/// How a descriptor of this process is open.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HeldAs {
    /// For metadata alone (`O_PATH`): it reads and writes nothing.
    Metadata,
    /// For reading and writing.
    ReadWrite,
    /// Any other way.
    Other,
}

/// How this process holds each of its descriptors that `picked` picks, by
/// the flags `/proc/self/fdinfo` shows; `picked` is given the descriptor's
/// entry under `/proc/self/fd`. A descriptor that closes while it is looked
/// at is one of another thread's and is skipped.
#[cfg(target_os = "linux")]
fn held_as(picked: impl Fn(&Path) -> bool) -> Vec<HeldAs> {
    // The access mode of the open flags, and reading with writing in it.
    const ACCESS: u32 = 0o3;
    const READ_WRITE: u32 = 0o2;
    let mut held = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return held;
    };
    for entry in entries.flatten() {
        if !picked(&entry.path()) {
            continue;
        }
        let info = Path::new("/proc/self/fdinfo").join(entry.file_name());
        let Ok(info) = std::fs::read_to_string(info) else {
            continue;
        };
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok());
        held.push(match flags {
            Some(flags) if flags & rustix::fs::OFlags::PATH.bits() != 0 => HeldAs::Metadata,
            Some(flags) if flags & ACCESS == READ_WRITE => HeldAs::ReadWrite,
            _ => HeldAs::Other,
        });
    }
    held.sort();
    held
}

/// Whether the descriptor at `fd`, an entry under `/proc/self/fd`, is open
/// on a writer's temporary in `folder`.
#[cfg(target_os = "linux")]
fn on_a_temporary_in(folder: &Path, fd: &Path) -> bool {
    std::fs::read_link(fd).is_ok_and(|target| {
        target.parent() == Some(folder)
            && target
                .file_name()
                .is_some_and(|name| fs_ops::is_atomic_write_temp_name(&name.to_string_lossy()))
    })
}

/// Whether the descriptor at `fd`, an entry under `/proc/self/fd`, is open
/// on the file `path` names now.
#[cfg(target_os = "linux")]
fn on_the_file_at(path: &Path, fd: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let node = |meta: std::fs::Metadata| (meta.dev(), meta.ino());
    match (std::fs::symlink_metadata(path), std::fs::metadata(fd)) {
        (Ok(named), Ok(held)) => node(named) == node(held),
        _ => false,
    }
}

/// What the process holds of a publication's file, and in what sequence
/// the publication goes, on Linux where both can be seen.
///
/// A numbered publication: at its publish step, before its last looks and
/// its rename, the temporary is held twice, by the handle that wrote it and
/// by the pin, which reads and writes nothing; and at the look after the
/// rename, the folder's sync and the sync of the root above it, the pin
/// alone holds the published file and no temporary is held. The pin is
/// opened after the temporary's last sync.
///
/// A judged publication that answers no number holds its temporary by the
/// writing handle alone, reaches none of the pin's points, and syncs as the
/// numbered one does.
#[cfg(target_os = "linux")]
fn arm_handles_through_a_publication() {
    use crate::fs_ops::durability_hooks::{self, Op};
    use crate::judged_publish_hooks;
    use std::sync::PoisonError;

    /// One thing a publication did, as its seams saw it.
    #[derive(Clone, Debug, PartialEq)]
    enum Did {
        Reached(Point),
        Made(Op),
    }

    /// What a step of the publication saw, once it ran.
    type Seen<T> = Arc<Mutex<Option<T>>>;

    for (writer, numbered) in [
        (Writer::Whole, true),
        (Writer::Staged, true),
        (Writer::Whole, false),
        (Writer::Staged, false),
    ] {
        let arm = format!("{writer:?}, numbered {numbered}");
        let f = fixture();
        let canonical = f.disk().canonicalize().unwrap();
        let (folder, path) = (canonical.join("notes"), canonical.join(FILE));
        let judgment = judged(&f, &arm);

        let did: Arc<Mutex<Vec<Did>>> = Arc::default();
        let at_publish: Seen<Vec<HeldAs>> = Arc::default();
        let at_compare: Seen<(Vec<HeldAs>, Vec<HeldAs>)> = Arc::default();

        let _step = judged_publish_hooks::set(&f.root().join(FILE), {
            let (seen, folder) = (Arc::clone(&at_publish), folder.clone());
            move || {
                let held = held_as(|fd| on_a_temporary_in(&folder, fd));
                *seen.lock().unwrap() = Some(held);
            }
        });
        let _points = move_hooks::observe({
            let root = f.root().to_path_buf();
            let (did, seen) = (Arc::clone(&did), Arc::clone(&at_compare));
            let (folder, path) = (folder.clone(), path.clone());
            move |reached| {
                if reached.scope != root {
                    return Ok(());
                }
                match reached.point {
                    Point::PinOpen | Point::PinNumber => {}
                    Point::NumberedCompare => {
                        let file = held_as(|fd| on_the_file_at(&path, fd));
                        let temporary = held_as(|fd| on_a_temporary_in(&folder, fd));
                        *seen.lock().unwrap() = Some((file, temporary));
                    }
                    _ => return Ok(()),
                }
                did.lock().unwrap().push(Did::Reached(reached.point));
                Ok(())
            }
        });
        // Every test's syncs come by here, on its own thread: a lock this
        // test poisoned must not fail them.
        let _ops = durability_hooks::observe({
            let did = Arc::clone(&did);
            move |op| {
                did.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(Did::Made(op.clone()));
                Ok(())
            }
        });

        let wrote = if numbered {
            write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n").map(|_| ())
        } else {
            write_judged(&f.workspace, writer, judgment, "fresh\n").map(|_| ())
        };
        assert!(wrote.is_ok(), "{arm}: {wrote:?}");

        let node = |path: &Path| durability_hooks::node(path).unwrap();
        let (file, notes, root) = (node(&path), node(&folder), node(&canonical));
        let mut did = did.lock().unwrap().clone();
        did.retain(|did| match did {
            Did::Reached(_) => true,
            Did::Made(Op::SyncFile(of)) => *of == file,
            Did::Made(Op::SyncDir(of)) => *of == notes || *of == root,
            Did::Made(Op::Publish { dir, .. }) => *dir == notes,
        });
        let synced = Did::Made(Op::SyncFile(file));
        let renamed_and_synced = [
            Did::Made(Op::Publish {
                dir: notes,
                leaf: "a.md".into(),
            }),
            Did::Made(Op::SyncDir(notes)),
            Did::Made(Op::SyncDir(root)),
        ];
        let (held_at_publish, held_at_compare) = (
            at_publish.lock().unwrap().clone(),
            at_compare.lock().unwrap().clone(),
        );
        if numbered {
            let mut sequence = vec![
                synced,
                Did::Reached(Point::PinOpen),
                Did::Reached(Point::PinNumber),
            ];
            sequence.extend(renamed_and_synced);
            sequence.push(Did::Reached(Point::NumberedCompare));
            assert!(
                did.ends_with(&sequence),
                "{arm}: the pin opens after the last sync of the temporary, and the name is \
                 looked at after the rename and its syncs: {did:?}"
            );
            assert_eq!(
                held_at_publish,
                Some(vec![HeldAs::Metadata, HeldAs::ReadWrite]),
                "{arm}: the temporary's descriptors before the rename"
            );
            assert_eq!(
                held_at_compare,
                Some((vec![HeldAs::Metadata], Vec::new())),
                "{arm}: after the rename and its syncs, the descriptors of the published file \
                 and of any temporary"
            );
        } else {
            let mut sequence = vec![synced];
            sequence.extend(renamed_and_synced);
            assert!(did.ends_with(&sequence), "{arm}: {did:?}");
            assert!(
                !did.iter().any(|did| matches!(did, Did::Reached(_))),
                "{arm}: no point of a pin: {did:?}"
            );
            assert_eq!(
                held_at_publish,
                Some(vec![HeldAs::ReadWrite]),
                "{arm}: the temporary's descriptors before the rename"
            );
            assert_eq!(held_at_compare, None, "{arm}: no look after the rename");
        }
    }
}

/// Another program's entry at the name by the publication's look after its
/// syncs: the write stands as published, and no number is answered for a
/// file the write did not make.
fn arm_name_taken_after_the_publication() {
    type Take = fn(&Path);
    let takes: [(&str, Take); 2] = [
        ("another file renamed over the name", |path| {
            let other = path.with_extension("other");
            std::fs::write(&other, "other\n")
                .expect("writing another file beside the published one");
            std::fs::rename(&other, path)
                .expect("renaming another file over the published file while its pin is open");
        }),
        ("the name unlinked and made anew", |path| {
            std::fs::remove_file(path).expect("removing the published file while its pin is open");
            std::fs::write(path, "other\n")
                .expect("making a new file at the removed file's name while its pin is open");
        }),
    ];
    for writer in [Writer::Whole, Writer::Staged] {
        for (how, take) in takes {
            let arm = format!("{how}, {writer:?}");
            let f = fixture();
            let path = f.disk().join(FILE);
            let judgment = judged(&f, &arm);
            let taken = path.clone();
            let observing = at_reach(f.root(), Point::NumberedCompare, 1, move || take(&taken));
            let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
            drop(observing);
            let published = assert_published(wrote, &arm);
            assert_eq!(
                published.number(),
                None,
                "{arm}: no number for a file the write did not make"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "other\n",
                "{arm}: the other program's file has the name"
            );
        }
    }
}

/// A pin that cannot be taken fails nothing: the write is published as it
/// is without one, answers no number, and does not look at the name again.
fn arm_pin_not_taken() {
    for writer in [Writer::Whole, Writer::Staged] {
        for (point, reaches) in [
            (Point::PinOpen, &[Point::PinOpen][..]),
            (Point::PinNumber, &[Point::PinOpen, Point::PinNumber][..]),
        ] {
            let arm = format!("an error at {point:?}, {writer:?}");
            let f = fixture();
            let path = f.disk().join(FILE);
            let judgment = judged(&f, &arm);
            let failing = move_hooks::fail_at(f.root(), FILE, point, 1);
            let log = move_hooks::log(&[f.root()]);
            let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
            let reached = pin_points(&log);
            drop((log, failing));
            let published = assert_published(wrote, &arm);
            assert_eq!(published.number(), None, "{arm}: no pin, no number");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "fresh\n",
                "{arm}: the file is published"
            );
            assert_eq!(
                published.stat(),
                &f.workspace.stat(FILE).unwrap(),
                "{arm}: the stat by the name after the write"
            );
            assert_eq!(reached, for_the_file(reaches), "{arm}: the points reached");
        }
    }
}

/// Another file at the temporary's name by the time the pin opens it is not
/// the file the writing handle holds: nothing is pinned, and no number is
/// answered for whatever the rename then gives the name.
#[cfg(unix)]
fn arm_temporary_name_taken_before_the_pin() {
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("{writer:?}");
        let f = fixture();
        let folder = f.disk().join("notes");
        let judgment = judged(&f, &arm);
        let took = Arc::new(AtomicUsize::new(0));
        let observing = at_reach(f.root(), Point::PinOpen, 1, {
            let (folder, took) = (folder.clone(), Arc::clone(&took));
            move || {
                for name in temporaries(&folder) {
                    let other = folder.join("other.md");
                    std::fs::write(&other, "other\n").unwrap();
                    std::fs::rename(&other, folder.join(name)).unwrap();
                    took.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
        drop(observing);
        assert_eq!(
            took.load(Ordering::SeqCst),
            1,
            "{arm}: the one temporary's name was taken"
        );
        let published = assert_published(wrote, &arm);
        assert_eq!(
            published.number(),
            None,
            "{arm}: no number by a pin of another file"
        );
    }
}

/// A changed stamp refuses both numbered writers as it refuses the writers
/// that answer no number: the file rewritten in place since it was
/// observed, its length and its time put back, keeps the name, and the
/// refused temporary is removed though the pin held it.
fn arm_changed_stamp_refuses_numbered_writes() {
    let f = fixture();
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "before the rewrite");
    rewrite_in_place(&f);
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("rewritten in place, {writer:?}");
        let judgment = observed.judgment().unwrap();
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
        assert_conflict(wrote, &arm);
        let now = std::fs::read_to_string(f.disk().join(FILE)).unwrap();
        assert_eq!(now, "omega\n", "{arm}: what the name holds");
        assert_eq!(
            temporaries(&f.disk().join("notes")),
            Vec::<String>::new(),
            "{arm}"
        );
    }
}

/// The numbered writers hold their text to the checks of the writers that
/// answer no number, ahead of everything else: a text over the budget
/// publishes nothing.
fn arm_numbered_writes_check_their_text() {
    let over = "a".repeat(usize::try_from(crate::workspace::TEXT_WRITE_LIMIT).unwrap() + 1);
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("{writer:?}");
        let f = fixture();
        let judgment = judged(&f, &arm);
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, &over);
        assert!(
            matches!(
                wrote,
                Err(WriteFailure {
                    error: ChanError::WriteTooLarge { .. },
                    published: Published::No,
                })
            ),
            "{arm}: {wrote:?}"
        );
        let now = std::fs::read_to_string(f.disk().join(FILE)).unwrap();
        assert_eq!(now, TEXT, "{arm}: what the name holds");
        assert_eq!(
            temporaries(&f.disk().join("notes")),
            Vec::<String>::new(),
            "{arm}"
        );
    }
}

/// A folder renamed aside, with another made at its path, between the pin
/// and the publication's last looks: nothing is published in either folder,
/// as for the writers that answer no number, and the temporary is removed
/// though the pin held it.
#[cfg(unix)]
fn arm_numbered_write_into_a_folder_renamed_aside() {
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("{writer:?}");
        let f = fixture();
        let (notes, aside) = (f.disk().join("notes"), f.disk().join("aside"));
        let judgment = judged(&f, &arm);
        let _step = crate::judged_publish_hooks::set(&f.root().join(FILE), {
            let (notes, aside) = (notes.clone(), aside.clone());
            move || {
                std::fs::rename(&notes, &aside).unwrap();
                std::fs::create_dir(&notes).unwrap();
            }
        });
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
        assert_conflict(wrote, &arm);
        let kept = std::fs::read_to_string(aside.join("a.md")).unwrap();
        assert_eq!(kept, TEXT, "{arm}: the judged file, where it went");
        let listed = |folder: &Path| -> Vec<String> {
            let names = std::fs::read_dir(folder).unwrap();
            names
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            (listed(&aside), listed(&notes)),
            (vec!["a.md".to_string()], Vec::new()),
            "{arm}: the two folders"
        );
    }
}

/// With device numbers moved before the workspace opened, the number a
/// publication answers is the one an observation of the published file
/// reads, the device moved alike.
fn arm_numbered_under_a_renumbering() {
    const DELTA: u64 = 0x1000;
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("{writer:?}");
        let (f, _renumbered) = fixture().reopen(|root| move_hooks::renumber(root, DELTA));
        let judgment = judged(&f, &arm);
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
        let published = assert_published(wrote, &arm);
        let observed = f.observe(FILE);
        assert_saw(&observed, Saw::Read, &arm);
        assert_eq!(observed.bytes(), Some("fresh\n".as_bytes()), "{arm}");
        assert!(published.number().is_some(), "{arm}: a number is answered");
        assert_eq!(
            published.number(),
            observed.number(),
            "{arm}: the publication's number and an observation's"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::symlink_metadata(f.disk().join(FILE)).unwrap();
            assert_eq!(
                published.number(),
                Some(move_hooks::number_unix(meta.dev() + DELTA, meta.ino())),
                "{arm}: the device carries the renumbering"
            );
        }
    }
}

/// The number reads of a numbered write are keyed by the file's path as an
/// observation spells it, however the writer was given the path: each of
/// its points is reached for that spelling.
fn arm_numbered_writes_read_under_the_observed_path() {
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("{writer:?}");
        let f = fixture();
        let judgment = judged(&f, &arm);
        let log = move_hooks::log(&[f.root()]);
        let wrote = write_numbered(&f.workspace, writer, "/notes/./a.md", judgment, "fresh\n");
        let reached = pin_points(&log);
        drop(log);
        assert_published(wrote, &arm);
        assert_eq!(
            reached,
            for_the_file(&[Point::PinOpen, Point::PinNumber, Point::NumberedCompare]),
            "{arm}: the points, for the path as an observation spells it"
        );
    }
}

/// A publication answers a file number only for the file it made: the
/// temporary is pinned before its writing handle closes, the pin is held
/// through the rename and its syncs, and only a name that then holds the
/// pinned file is given its number.
#[test]
fn numbered_publications_answer_only_the_pinned_temporarys_number() {
    arm_numbered_writes_answer_their_file();
    #[cfg(target_os = "linux")]
    arm_handles_through_a_publication();
    arm_name_taken_after_the_publication();
    arm_pin_not_taken();
    #[cfg(unix)]
    arm_temporary_name_taken_before_the_pin();
    arm_changed_stamp_refuses_numbered_writes();
    arm_numbered_writes_check_their_text();
    #[cfg(unix)]
    arm_numbered_write_into_a_folder_renamed_aside();
    arm_numbered_under_a_renumbering();
    arm_numbered_writes_read_under_the_observed_path();
}

/// What one numbered write of the fixture's file by `writer` answers, with
/// `step` run just before its last look at the file's path, after its
/// rename and its syncs.
#[cfg(unix)]
fn numbered_with_a_step_before_the_last_look(
    f: &Fixture,
    writer: Writer,
    arm: &str,
    step: impl Fn() + Send + Sync + 'static,
) -> std::result::Result<PublishedFile, WriteFailure> {
    let judgment = judged(f, arm);
    let observing = at_reach(f.root(), Point::NumberedCompare, 1, step);
    let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
    drop(observing);
    wrote
}

/// A numbered publication answers a number, and the stat beside it, only
/// for the file its path names from the root at its last look: the path is
/// walked once more with no link followed and the name is opened once, and
/// both answers are that one handle's. The file's folder renamed aside
/// inside the root after the rename, with another folder put at its path,
/// leaves the published file where the path no longer leads: no number is
/// answered beside the stat of what the path holds by then. The root's
/// check follows the look, so a root replaced at its path fails the write
/// and answers no number. A step of the look that fails answers none
/// either.
#[test]
fn numbered_publications_answer_for_the_file_at_their_path() {
    /// What another program's file holds: another length than the text the
    /// publications write, so the two files' stats differ whatever the
    /// clock stamps them with.
    const OTHER: &str = "another file\n";

    #[cfg(unix)]
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("the folder replaced by one that holds another file, {writer:?}");
        let f = fixture();
        let (notes, aside) = (f.disk().join("notes"), f.disk().join("aside"));
        let wrote = numbered_with_a_step_before_the_last_look(&f, writer, &arm, {
            let (notes, aside) = (notes.clone(), aside.clone());
            move || {
                std::fs::rename(&notes, &aside)
                    .expect("renaming the published file's folder aside while its pin is open");
                std::fs::create_dir(&notes).expect("making another folder at the folder's path");
                std::fs::write(notes.join("a.md"), OTHER)
                    .expect("writing another file at the published file's path");
            }
        });
        let published = assert_published(wrote, &arm);
        assert_eq!(
            (
                std::fs::read_to_string(aside.join("a.md")).unwrap(),
                std::fs::read_to_string(notes.join("a.md")).unwrap(),
            ),
            ("fresh\n".to_string(), OTHER.to_string()),
            "{arm}: the published file went aside with its folder, and the path holds another"
        );
        assert_eq!(
            published.number(),
            None,
            "{arm}: no number for a file the path does not name"
        );
        assert_eq!(
            published.stat(),
            &f.workspace.stat(FILE).unwrap(),
            "{arm}: the stat of what the path holds"
        );
        assert_eq!(published.stat().size, OTHER.len() as u64, "{arm}");

        // The folder put at the path holds the published file itself, by a
        // second name of it: the path names the file the write made.
        let arm = format!("the folder replaced by one that holds the published file, {writer:?}");
        let f = fixture();
        let (notes, aside) = (f.disk().join("notes"), f.disk().join("aside"));
        let wrote = numbered_with_a_step_before_the_last_look(&f, writer, &arm, {
            let (notes, aside) = (notes.clone(), aside.clone());
            move || {
                std::fs::rename(&notes, &aside)
                    .expect("renaming the published file's folder aside while its pin is open");
                std::fs::create_dir(&notes).expect("making another folder at the folder's path");
                std::fs::hard_link(aside.join("a.md"), notes.join("a.md"))
                    .expect("linking the published file into the folder at its path");
            }
        });
        let published = assert_published(wrote, &arm);
        assert_eq!(
            number_at_path(&notes.join("a.md")),
            number_at_path(&aside.join("a.md")),
            "{arm}: one file under both folders"
        );
        assert_eq!(
            published.number(),
            Some(number_at_path(&notes.join("a.md"))),
            "{arm}: the number of the file the path names"
        );
        assert_eq!(
            published.stat(),
            &f.workspace.stat(FILE).unwrap(),
            "{arm}: the stat of the file the path names"
        );
        assert_eq!(published.stat().size, "fresh\n".len() as u64, "{arm}");

        // The root itself renamed aside, with another directory at its
        // path: the look walks from the handle of the root that went aside
        // and still finds the file there, and the root's check after it
        // fails the write.
        let arm = format!("the root replaced at its path, {writer:?}");
        let f = fixture();
        let aside = Arc::new(Mutex::new(None));
        let wrote = numbered_with_a_step_before_the_last_look(&f, writer, &arm, {
            let (disk, keep) = (f.disk().to_path_buf(), Arc::clone(&aside));
            move || *keep.lock().unwrap() = Some(replace_root(&disk))
        });
        assert!(
            aside.lock().unwrap().is_some(),
            "{arm}: the root was replaced"
        );
        assert!(
            matches!(
                wrote,
                Err(WriteFailure {
                    error: ChanError::WorkspaceRootMissing(_),
                    published: Published::Unknown,
                })
            ),
            "{arm}: {wrote:?}"
        );
    }

    // The name is given to another file once the look has opened it: the
    // look answers for the file it opened, the published one, with that
    // file's number and that file's stat, whatever the path holds after.
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("another file renamed over the path once the look opened it, {writer:?}");
        let f = fixture();
        let path = f.disk().join(FILE);
        let judgment = judged(&f, &arm);
        let opened = Arc::new(Mutex::new(None));
        let observing = move_hooks::observe({
            let (root, path) = (f.root().to_path_buf(), path.clone());
            let opened = Arc::clone(&opened);
            move |reached| {
                let mut opened = opened.lock().unwrap();
                if reached.scope == root
                    && reached.point == Point::NumberRead
                    && reached.item == FILE
                    && opened.is_none()
                {
                    *opened = Some(number_at_path(&path));
                    let other = path.with_extension("other");
                    std::fs::write(&other, OTHER)
                        .expect("writing another file beside the published one");
                    std::fs::rename(&other, &path)
                        .expect("renaming another file over the published file as it is looked at");
                }
                Ok(())
            }
        });
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
        drop(observing);
        let published = assert_published(wrote, &arm);
        let opened = *opened.lock().unwrap();
        assert!(
            opened.is_some(),
            "{arm}: the look read the number of the file it opened"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            OTHER,
            "{arm}: the path holds the other file"
        );
        assert_eq!(
            published.number(),
            opened,
            "{arm}: the number of the published file, which the look opened"
        );
        assert_eq!(
            published.stat().size,
            "fresh\n".len() as u64,
            "{arm}: the stat of the published file, not of what the path holds by then"
        );
        assert_eq!(
            f.workspace.stat(FILE).unwrap().size,
            OTHER.len() as u64,
            "{arm}: the stat by the path is the other file's"
        );
    }

    for writer in [Writer::Whole, Writer::Staged] {
        for point in [Point::NumberedCompare, Point::NumberRead] {
            let arm = format!("an error at {point:?} of the last look, {writer:?}");
            let f = fixture();
            let path = f.disk().join(FILE);
            let judgment = judged(&f, &arm);
            let failing = move_hooks::fail_at(f.root(), FILE, point, 1);
            let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
            drop(failing);
            let published = assert_published(wrote, &arm);
            assert_eq!(
                published.number(),
                None,
                "{arm}: no number by a look that failed"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "fresh\n",
                "{arm}: the file is published"
            );
            assert_eq!(
                published.stat(),
                &f.workspace.stat(FILE).unwrap(),
                "{arm}: the stat by the name after the write"
            );
        }
    }
}

/// The last comparison of a judgment of an observed read opens the file's
/// name once, and that one handle answers the judged file's number first
/// and the file's length and times last. A write in place made between the
/// two reads is therefore in what the comparison reads: the publication is
/// refused and the edit is kept. The edit changes the file's length, so no
/// clock decides whether it shows.
#[test]
fn an_edit_in_place_during_the_last_comparison_refuses_the_write() {
    for writer in [Writer::Whole, Writer::Staged] {
        let arm = format!("{writer:?}");
        let f = fixture();
        let path = f.disk().join(FILE);
        let judgment = judged(&f, &arm);
        let edits = Arc::new(AtomicUsize::new(0));
        let observing = at_reach(f.root(), Point::JudgedStamp, 1, {
            let (path, edits) = (path.clone(), Arc::clone(&edits));
            move || {
                let mut file = std::fs::File::options()
                    .append(true)
                    .open(&path)
                    .expect("opening the judged file to write in place");
                std::io::Write::write_all(&mut file, b"more\n")
                    .expect("writing the judged file in place");
                edits.fetch_add(1, Ordering::SeqCst);
            }
        });
        let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
        drop(observing);
        assert_eq!(
            edits.load(Ordering::SeqCst),
            1,
            "{arm}: the file was written in place once, between the comparison's two reads"
        );
        assert_conflict(wrote, &arm);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha\nmore\n",
            "{arm}: the edit is kept"
        );
        assert_eq!(
            temporaries(&f.disk().join("notes")),
            Vec::<String>::new(),
            "{arm}"
        );
    }

    // Between the comparison's look at the name and its open of it, another
    // program gives the name another entry. What the open then finds is not
    // a file the comparison can prove to be the judged one, whether it
    // opens as another entry, is a link, or refuses to be opened: each is
    // the conflict, and the other program's entry keeps the name.
    #[cfg(unix)]
    {
        type Give = fn(&Path);
        let gives: [(&str, Give); 3] = [
            ("another file", |path| {
                let other = path.with_extension("other");
                std::fs::write(&other, "other\n").expect("writing another file");
                std::fs::rename(&other, path).expect("renaming another file over the name");
            }),
            ("a link to another file", |path| {
                let (other, link) = (path.with_extension("other"), path.with_extension("link"));
                std::fs::write(&other, "other\n").expect("writing another file");
                std::os::unix::fs::symlink("a.other", &link).expect("making a link to it");
                std::fs::rename(&link, path).expect("renaming the link over the name");
            }),
            ("a file that refuses to be opened", |path| {
                use std::os::unix::fs::PermissionsExt as _;
                let other = path.with_extension("other");
                std::fs::write(&other, "other\n").expect("writing another file");
                std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000))
                    .expect("taking every permission from it");
                std::fs::rename(&other, path).expect("renaming it over the name");
            }),
        ];
        let refused = "a conflict that published nothing".to_string();
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for writer in [Writer::Whole, Writer::Staged] {
            for (what, give) in gives {
                let arm = format!("the name given {what} before the open, {writer:?}");
                let f = fixture();
                let path = f.disk().join(FILE);
                let judgment = judged(&f, &arm);
                let given = Arc::new(Mutex::new(Vec::new()));
                let observing = move_hooks::observe({
                    let (root, path) = (f.root().to_path_buf(), path.clone());
                    let given = Arc::clone(&given);
                    // The pin opens the temporary's name first: the open
                    // that follows the pin's number is the comparison's.
                    let pinned = std::sync::atomic::AtomicBool::new(false);
                    move |reached| {
                        if reached.scope != root {
                            return Ok(());
                        }
                        match reached.point {
                            Point::PinNumber => pinned.store(true, Ordering::SeqCst),
                            Point::EntryOpen if pinned.load(Ordering::SeqCst) => {
                                let mut given = given.lock().unwrap();
                                if given.is_empty() {
                                    give(&path);
                                }
                                given.push(number_at_path(&path));
                            }
                            _ => {}
                        }
                        Ok(())
                    }
                });
                let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
                drop(observing);
                let given = given.lock().unwrap().clone();
                assert_eq!(
                    given,
                    [number_at_path(&path)],
                    "{arm}: the name was given away once, between the look and the open, and the \
                     entry it was given keeps it"
                );
                assert_eq!(
                    temporaries(&f.disk().join("notes")),
                    Vec::<String>::new(),
                    "{arm}"
                );
                let answered = match &wrote {
                    Err(WriteFailure {
                        error: ChanError::WriteConflict { .. },
                        published: Published::No,
                    }) => refused.clone(),
                    other => format!("{other:?}"),
                };
                answers.push((arm.clone(), answered));
                expected.push((arm, refused.clone()));
            }
        }
        assert_eq!(
            answers, expected,
            "what each write answered for a name given away before the comparison's open"
        );
    }

    // The folder made unsearchable ahead of the comparison: the name cannot
    // be looked at, which says nothing of what it holds. That failure is
    // the write's own error, as it is for a judgment that compares no whole
    // number, and no conflict.
    #[cfg(unix)]
    if !rustix::process::geteuid().is_root() {
        use std::os::unix::fs::PermissionsExt as _;
        for writer in [Writer::Whole, Writer::Staged] {
            let arm = format!("the folder made unsearchable before the look, {writer:?}");
            let f = fixture();
            let notes = f.disk().join("notes");
            let judgment = judged(&f, &arm);
            let observing = at_reach(f.root(), Point::PinNumber, 1, {
                let notes = notes.clone();
                move || {
                    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o600))
                        .expect("taking the search permission from the file's folder");
                }
            });
            let wrote = write_numbered(&f.workspace, writer, FILE, judgment, "fresh\n");
            drop(observing);
            std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                matches!(
                    wrote,
                    Err(WriteFailure {
                        error: ChanError::Io(_),
                        published: Published::No,
                    })
                ),
                "{arm}: {wrote:?}"
            );
            assert_eq!(
                std::fs::read_to_string(notes.join("a.md")).unwrap(),
                TEXT,
                "{arm}: the judged file keeps the name"
            );
        }
    }
}
