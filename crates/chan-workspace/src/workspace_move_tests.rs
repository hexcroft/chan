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

/// A judgment of an observed file refuses a write once the file was
/// rewritten in place, its length and its time put back.
fn arm_judgment_of_a_rewritten_file() {
    let f = fixture();
    let path = f.disk().join(FILE);
    let folder =
        cap_std::fs::Dir::open_ambient_dir(f.disk().join("notes"), cap_std::ambient_authority())
            .unwrap();
    let leaf = std::ffi::OsStr::new("a.md");
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, "before the rewrite");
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
