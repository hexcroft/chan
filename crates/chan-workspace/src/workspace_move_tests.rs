use super::*;
use crate::file_identity::file_at;
use crate::fs_ops::{Published, WriteFailure};
use crate::library::Library;
use crate::move_hooks::{self, Point};
use crate::move_intent::Stamp;
use crate::move_kill_tests::{self, Child, Fail, KillAt, Scope};
use crate::move_volume::{label, RootVolume};
use crate::rooted_fs::{Look, LookedFile, ObservedRead};
use crate::sidecar_store::stages::Stage as StoreStage;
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
    _volume: Option<move_hooks::Fed>,
}

fn open(library: &Library, root: &Path) -> Arc<Workspace> {
    let workspace = library.open_workspace(root).unwrap();
    workspace.stop_open_recovery();
    workspace
}

fn fixture() -> Fixture {
    fixture_on(true)
}

/// The fixture with no volume chosen for it: its moves are judged by what
/// its volume reads, or by what a test feeds for those reads.
fn unforced() -> Fixture {
    fixture_on(false)
}

fn fixture_on(chosen: bool) -> Fixture {
    fixture_in(tempfile::tempdir().unwrap(), chosen)
}

/// The fixture in a directory of its own under `base`, for a test that
/// picks the volume its tree is on.
fn fixture_under(base: &Path) -> Fixture {
    fixture_in(tempfile::TempDir::new_in(base).unwrap(), true)
}

fn fixture_in(dir: tempfile::TempDir, chosen: bool) -> Fixture {
    fixture_with_config(dir, tempfile::tempdir().unwrap(), chosen)
}

/// The fixture over `dir`, its library's home in `config`.
fn fixture_with_config(dir: tempfile::TempDir, config: tempfile::TempDir, chosen: bool) -> Fixture {
    std::fs::create_dir(dir.path().join("notes")).unwrap();
    std::fs::write(dir.path().join(FILE), TEXT).unwrap();
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(dir.path()).unwrap();
    let workspace = open(&library, dir.path());
    let volume = chosen.then(|| move_hooks::volume(workspace.root()));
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
    assert_eq!(observed.stat(), Some(&f.workspace.stat(FILE).unwrap()));
    assert_eq!(f.observe("notes/none.md").stat(), None);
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
    let other_case = if folds(&f) {
        Unproved::Spelling
    } else {
        Unproved::Absent
    };
    for path in ["notes/A.md", "Notes/a.md", "a/B/c/d.md"] {
        assert_saw(&f.observe(path), unproved(other_case), path);
    }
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
    // The value's handle is on the file. Windows keeps every folder above
    // an open file at its name; elsewhere the folder renames under it.
    #[cfg(windows)]
    {
        let refused = std::fs::rename(&notes, &moved);
        assert_eq!(
            refused.as_ref().map_err(std::io::Error::kind),
            Err(std::io::ErrorKind::PermissionDenied),
            "with the observation alive: {refused:?}"
        );
        drop(observed);
        let renamed = std::fs::rename(&notes, &moved);
        assert!(renamed.is_ok(), "with the observation dropped: {renamed:?}");
    }
    #[cfg(not(windows))]
    {
        let renamed = std::fs::rename(&notes, &moved);
        assert!(renamed.is_ok(), "with the observation alive: {renamed:?}");
        drop(observed);
    }
    let renamed = std::fs::rename(&moved, &notes);
    assert!(renamed.is_ok(), "back at its name: {renamed:?}");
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
        assert_read_without_root(&f, "on a volume no record names");
    }
}

fn assert_read_without_root(f: &Fixture, arm: &str) {
    let observed = f.observe(FILE);
    assert_saw(&observed, Saw::Read, arm);
    let evidence = observed.evidence().unwrap();
    assert_eq!(evidence.root, None, "{arm}: an image of no root");
    assert_eq!(
        observed.against(&evidence),
        Proof::Unproved(Unproved::Identity),
        "{arm}: an image of no root proves nothing"
    );
}

fn assert_mac_fallback(fs_type: &str, local: bool, volume_uuid: Option<[u8; 16]>) {
    let f = unforced();
    let _fed = [("", 2), ("notes", 3), (FILE, 4)].map(|(rel, ino)| {
        let domain = RawDomain::Mac {
            fs_type: fs_type.to_string(),
            local,
            dev: 16_777_234,
            ino,
            volume_uuid,
        };
        move_hooks::feed_domain(f.root(), rel, domain)
    });
    assert_read_without_root(&f, fs_type);
    planned(&f, FILE, BESIDE, MoveArm::Fallback, MoveArm::Fallback);
}

#[test]
fn a_mac_volume_outside_local_apfs_is_read_without_a_uuid() {
    assert_mac_fallback("hfs", true, None);
    assert_mac_fallback("smbfs", false, None);
    assert_mac_fallback("apfs", false, None);
}

#[test]
fn a_mac_volume_reporting_a_uuid_on_hfs_still_has_no_recorded_root() {
    assert_mac_fallback("hfs", true, Some([0x22; 16]));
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
    let expected = if folds(&f) {
        Unproved::Spelling
    } else {
        Unproved::Absent
    };
    assert_saw(&f.observe(FILE), Saw::Unproved(expected), "renamed folder");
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

// A move's plan, its seal and the seal's unwind.

const EPOCH: &str = "00112233445566778899aabbccddeeff";

/// The fixture's file under another name of its folder: the destination of
/// most moves of these tests.
const BESIDE: &str = "notes/b.md";

/// The class and the rename plan of the move of `from` to `to`, and then
/// the plan of that move.
fn plan(f: &Fixture, from: &str, to: &str) -> Result<MovePlan> {
    let class = MoveClass::classify(&f.workspace, from, to)?;
    let rename = f.workspace.plan_rename(from, to, None, &|| false)?;
    f.workspace.plan_move(&class, &rename)
}

/// Every class a plan was reached with under the log's scopes, each with
/// the source it was reached for.
fn classified(log: &move_hooks::Log) -> Vec<(MoveArm, String)> {
    let entries = log.entries().into_iter();
    entries
        .filter_map(|(point, item)| match point {
            Point::Classified(arm) => Some((arm, item)),
            _ => None,
        })
        .collect()
}

/// Plan the move of `from` to `to`, which must be planned once, with the
/// class `class`, and answer the plan, whose arm must be `arm`.
#[track_caller]
fn planned(f: &Fixture, from: &str, to: &str, class: MoveArm, arm: MoveArm) -> MovePlan {
    let log = move_hooks::log(&[f.root()]);
    let plan = plan(f, from, to)
        .unwrap_or_else(|error| panic!("planning the move of {from} to {to}: {error}"));
    assert_eq!(
        classified(&log),
        vec![(class, from.to_string())],
        "the move of {from} to {to} is planned once, with its class"
    );
    assert_eq!(plan.arm(), arm, "the plan of the move of {from} to {to}");
    plan
}

/// Plan a move that is recorded.
#[track_caller]
fn stable(f: &Fixture, from: &str, to: &str) -> MovePlan {
    planned(f, from, to, MoveArm::Stable, MoveArm::Stable)
}

/// The manifest of a move that carries one document with its history: the
/// file at `path`, which the move takes to `new_path`.
fn carrying(path: &str, new_path: &str, vouched: Option<Landed>) -> MoveManifest {
    MoveManifest {
        lineages: vec![MovedLineage {
            path: path.to_string(),
            epoch: EPOCH.to_string(),
            new_path: new_path.to_string(),
        }],
        sources: vec![MoveSource {
            path: path.to_string(),
            new_path: new_path.to_string(),
            kind: SourceKind::Document,
            state: SourceState::Clean,
            vouched,
        }],
        ..MoveManifest::default()
    }
}

/// What a step of a move answered, without what it holds.
fn answered<T>(answer: &std::result::Result<T, MoveFault>) -> String {
    match answer {
        Ok(_) => "ok".to_string(),
        Err(MoveFault::Unsealed(error)) => format!("unsealed: {error}"),
        Err(MoveFault::Uncertain { error, .. }) => format!("uncertain: {error}"),
        Err(MoveFault::NeedsSpare(_)) => "needs its spare".to_string(),
        Err(MoveFault::Unpublished { error, .. }) => format!("unpublished: {error}"),
    }
}

/// Plan the move of the fixture's file to `notes/b.md`, read its one
/// document and seal it: the private names the plan reserved, and the
/// seal's answer.
#[track_caller]
fn seal_beside(f: &Fixture) -> (Vec<String>, std::result::Result<SealedMove, MoveFault>) {
    seal_to(f, BESIDE)
}

/// Plan the move of the fixture's file to `to`, read its one document and
/// seal it: the private names the plan reserved, and the seal's answer.
#[track_caller]
fn seal_to(f: &Fixture, to: &str) -> (Vec<String>, std::result::Result<SealedMove, MoveFault>) {
    let plan = stable(f, FILE, to);
    let reserved = plan.reserved();
    let evidence = plan
        .read_sources(&f.workspace, carrying(FILE, to, None))
        .unwrap_or_else(|error| panic!("reading the sources of {FILE}: {error}"));
    (reserved, plan.seal(&f.workspace, evidence))
}

/// The root of the fixture's editor store, the scope of its stages.
fn store_root(f: &Fixture) -> std::path::PathBuf {
    f.workspace.editor_sessions().unwrap().root().to_path_buf()
}

/// The names in `dir`, sorted; a directory that is not there holds none.
fn names_in(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Every file of the fixture's store that stands for a move, by its
/// store-relative name.
fn records(f: &Fixture) -> Vec<String> {
    let store = store_root(f);
    let of = |dir: &'static str| {
        let names = names_in(&store.join(dir)).into_iter();
        names.map(move |name| format!("{dir}/{name}"))
    };
    of("moves").chain(of("moves-held")).collect()
}

/// The open record of the move `id` as its file spells it.
fn open_record(f: &Fixture, id: &str) -> serde_json::Value {
    let path = store_root(f).join(format!("moves/{id}.json"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|error| panic!("reading the record {}: {error}", path.display()));
    serde_json::from_slice(&bytes).unwrap()
}

/// Whether the store's reads answer nothing at all: no open record, no
/// held envelope, nothing uncertain and nothing unread.
fn no_intents(f: &Fixture) -> bool {
    let found = f.workspace.move_store().unwrap().open_intents().unwrap();
    found.intents.is_empty()
        && found.held.is_empty()
        && found.uncertain.is_empty()
        && found.unproved.is_empty()
}

/// Fail every reach of one of `points` under `scope` until the guard
/// drops.
#[cfg(unix)]
fn failing(scope: &Path, points: &[Point]) -> move_hooks::Observing {
    let (scope, points) = (scope.to_path_buf(), points.to_vec());
    move_hooks::observe(move |reached| {
        if reached.scope == scope && points.contains(&reached.point) {
            return Err(std::io::Error::other(format!(
                "a test fails every {:?}",
                reached.point
            )));
        }
        Ok(())
    })
}

/// The identity of the seeded records: an entry of an ext4 volume that is
/// none of the fixture's.
const SEEDED_IDENTITY: &str = r#"{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null}"#;

/// The bytes of a record of a move of `drafts/x.md` to `drafts/y.md` that
/// carries nothing, at the place `order` of its store's sequence: done, or
/// open with `private_leaf` as its private name. Written key by key as a
/// record is spelled.
fn bare_record(id: &str, order: u64, private_leaf: Option<&str>, done: bool) -> Vec<u8> {
    let quoted = |text: &str| format!(r#""{text}""#);
    let null = || "null".to_string();
    let empty = || "[]".to_string();
    let stamp = r#"{"dev":"2049","id":"131080"}"#;
    let values = [
        "1".to_string(),
        quoted(id),
        quoted(&order.to_string()),
        quoted("drafts/x.md"),
        quoted("drafts/y.md"),
        quoted("file"),
        SEEDED_IDENTITY.to_string(),
        format!(r#"{{"src":{stamp},"dst":{stamp}}}"#),
        "false".to_string(),
        private_leaf.map_or_else(null, quoted),
        null(),
        null(),
        null(),
        null(),
        null(),
        empty(),
        empty(),
        empty(),
        empty(),
        done.to_string(),
        quoted(if done { "Done" } else { "Open" }),
        quoted("1798400000000"),
        if done {
            quoted("1798400000500")
        } else {
            null()
        },
    ];
    let digest = hex(&Sha256::digest(format!("[{}]", values.join(","))));
    let fields: Vec<String> = KEYS
        .iter()
        .zip(&values)
        .map(|(key, value)| format!(r#""{key}":{value}"#))
        .collect();
    format!(r#"{{{},"sha256":"{digest}"}}"#, fields.join(",")).into_bytes()
}

/// The bytes of a held envelope that holds the open record `open` with no
/// path and no private name owed.
fn bare_envelope(open: &[u8]) -> Vec<u8> {
    let open = std::str::from_utf8(open).unwrap();
    let digest = hex(&Sha256::digest(format!("[1,{open},[],[]]")));
    format!(r#"{{"format":1,"open":{open},"private_pending":[],"paths":[],"sha256":"{digest}"}}"#)
        .into_bytes()
}

/// Put `envelope` in the fixture's store as the held envelope of the move
/// `id`.
fn seed_held(f: &Fixture, id: &str, envelope: &[u8]) {
    let held = store_root(f).join("moves-held");
    std::fs::create_dir_all(&held).unwrap();
    std::fs::write(held.join(format!("{id}.json")), envelope).unwrap();
}

/// The fixture's store must read every record seeded in it.
#[track_caller]
fn assert_seeded(f: &Fixture, opens: usize, dones: usize, held: usize) {
    let scan = f.workspace.move_store().unwrap().scan();
    assert_eq!(
        (
            scan.opens.len(),
            scan.dones.len(),
            scan.held.len(),
            scan.unreadable
        ),
        (opens, dones, held, Vec::new()),
        "the seeded records are read as records"
    );
}

#[test]
fn intent_sequence_starts_above_every_recorded_one() {
    // An open record, a done one and a held envelope, each at its place.
    let f = fixture();
    seed(
        &f,
        &"a".repeat(32),
        &bare_record(&"a".repeat(32), 5, None, false),
    );
    seed(
        &f,
        &"b".repeat(32),
        &bare_record(&"b".repeat(32), 9, None, true),
    );
    let held = bare_record(&"c".repeat(32), 12, None, false);
    seed_held(&f, &"c".repeat(32), &bare_envelope(&held));
    assert_seeded(&f, 1, 1, 1);
    let (_, sealed) = seal_beside(&f);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
    let record = open_record(&f, sealed.intent_id());
    assert_eq!(
        record["order"], "13",
        "a move is sealed one above the largest place of an open record (5), a done record (9) \
         and a held envelope (12)"
    );
    let intents = f.workspace.move_store().unwrap().open_intents().unwrap();
    let orders: Vec<(String, u64)> = intents
        .intents
        .iter()
        .map(|intent| (intent.intent_id().to_string(), intent.order()))
        .collect();
    assert!(
        orders.contains(&(sealed.intent_id().to_string(), 13)),
        "the store reads the sealed move at its place: {orders:?}"
    );

    // A record at the last place there is: no move is sealed after it.
    let f = fixture();
    let last = "d".repeat(32);
    seed(&f, &last, &bare_record(&last, u64::MAX, None, false));
    assert_seeded(&f, 1, 0, 0);
    let (reserved, sealed) = seal_beside(&f);
    assert!(
        matches!(sealed, Err(MoveFault::Unsealed(_))),
        "a store whose sequence is spent seals nothing: {}",
        answered(&sealed)
    );
    assert_eq!(
        records(&f),
        vec![format!("moves/{last}.json")],
        "nothing was written to the store"
    );
    assert_eq!(
        names_in(&f.disk().join("notes")),
        vec!["a.md".to_string()],
        "nothing was made beside the source (reserved {reserved:?})"
    );
}

#[cfg(unix)]
#[test]
fn planned_private_names_skip_every_pending_manifest_name() {
    const RECORDED: &str = ".chan-write-new-1f-0000000000000007";

    // With no record that holds it, the fed name is the plan's first.
    let f = fixture();
    let fed = move_hooks::feed_name(f.root(), RECORDED);
    let reserved = stable(&f, FILE, BESIDE).reserved();
    drop(fed);
    assert_eq!(
        reserved.first().map(String::as_str),
        Some(format!("notes/{RECORDED}").as_str()),
        "a fed name is the first private name a plan draws: {reserved:?}"
    );

    // A held envelope records the name: the plan passes it over.
    let f = fixture();
    let id = "e".repeat(32);
    let open = bare_record(&id, 3, Some(RECORDED), false);
    seed_held(&f, &id, &bare_envelope(&open));
    assert_seeded(&f, 0, 0, 1);
    let fed = move_hooks::feed_name(f.root(), RECORDED);
    let reserved = stable(&f, FILE, BESIDE).reserved();
    drop(fed);
    let private = reserved.first().cloned().unwrap_or_default();
    assert_ne!(
        private,
        format!("notes/{RECORDED}"),
        "a name a held envelope records is never reserved again: {reserved:?}"
    );
    let leaf = private.strip_prefix("notes/").unwrap_or("");
    assert!(
        fs_ops::is_made_temp_name(leaf),
        "the plan reserves another private name in the source's folder: {reserved:?}"
    );

    // A record that cannot be read may hold any name: no plan is made.
    let f = fixture();
    seed(&f, &"f".repeat(32), b"no record");
    let unknown = plan(&f, FILE, BESIDE);
    assert!(
        unknown.is_err(),
        "a store with a record that cannot be read refuses the plan: {:?}",
        unknown.as_ref().map(MovePlan::reserved)
    );
}

#[cfg(unix)]
#[test]
fn an_occupant_at_a_reserved_private_name_unwinds_to_the_source() {
    let f = fixture();
    let source = f.disk().join(FILE);
    let source_number = number_at_path(&source);
    let plan = stable(&f, FILE, BESIDE);
    let reserved = plan.reserved();
    let private = reserved
        .first()
        .cloned()
        .expect("a private name is reserved");
    let occupant = f.disk().join(&private);
    let planted = Arc::new(Mutex::new(None));
    let planting = at_reach(f.root(), Point::PlaceholderCreate, 1, {
        let (occupant, planted) = (occupant.clone(), Arc::clone(&planted));
        move || {
            std::fs::write(&occupant, b"theirs").unwrap();
            *planted.lock().unwrap() = Some(number_at_path(&occupant));
        }
    });
    let evidence = plan
        .read_sources(&f.workspace, carrying(FILE, BESIDE, None))
        .unwrap();
    let sealed = plan.seal(&f.workspace, evidence);
    drop(planting);
    assert!(
        matches!(
            &sealed,
            Err(MoveFault::Unsealed(ChanError::PathAlreadyExists(taken))) if *taken == private
        ),
        "an occupied private name unseals the move, naming {private}: {}",
        answered(&sealed)
    );
    assert!(no_intents(&f), "the store answers no move");
    assert_eq!(records(&f), Vec::<String>::new(), "no record is left");
    assert_eq!(
        (std::fs::read(&source).unwrap(), number_at_path(&source)),
        (TEXT.as_bytes().to_vec(), source_number),
        "the source keeps its bytes and its number"
    );
    let planted = planted.lock().unwrap().expect("the occupant was planted");
    assert_eq!(
        (std::fs::read(&occupant).unwrap(), number_at_path(&occupant)),
        (b"theirs".to_vec(), planted),
        "the occupant keeps its bytes and its number"
    );
}

/// A read of a Linux volume a move record can name, for the entry `ino`
/// of it.
fn ext4_entry(ino: u64) -> RawDomain {
    RawDomain::Linux {
        magic: 0xEF53,
        fsid: [0x5eed_0001, 0x0bad_cafe],
        mount_id: Some(41),
        subvol: None,
        dev: 2049,
        ino,
    }
}

/// Feed each of `rels` a read of one same ext4 volume, an entry of its
/// own each, with `change` applied to the reads of `changed`.
fn feed_volume(
    f: &Fixture,
    rels: &[&str],
    changed: &[&str],
    change: impl Fn(&RawDomain) -> RawDomain,
) -> Vec<move_hooks::Fed> {
    let reads = rels.iter().zip(2..);
    reads
        .map(|(rel, ino)| {
            let read = ext4_entry(ino);
            let read = if changed.contains(rel) {
                change(&read)
            } else {
                read
            };
            move_hooks::feed_domain(f.root(), rel, read)
        })
        .collect()
}

#[test]
fn classification_takes_the_nearest_existing_ancestor_and_rechecks_created_parents() {
    const TO: &str = "archive/2026/a.md";
    let all = ["", "notes", FILE, "archive", "archive/2026"];
    let same = |read: &RawDomain| read.clone();
    let classify = |f: &Fixture, to: &str| MoveClass::classify(&f.workspace, FILE, to);
    let made = |f: &Fixture| std::fs::create_dir_all(f.disk().join("archive/2026")).unwrap();
    let rename = |f: &Fixture| f.workspace.plan_rename(FILE, TO, None, &|| false).unwrap();

    // The destination's two folders are not there: the class is found from
    // the root, the nearest folder that is, and nothing is made.
    let f = unforced();
    let fed = feed_volume(&f, &all, &[], same);
    let class = classify(&f, TO).unwrap();
    assert_eq!(class.arm(), MoveArm::Stable, "two folders missing");
    assert!(
        !f.disk().join("archive").exists(),
        "classifying makes no folder"
    );
    // Made since, and in the root's volume: the plan stands.
    made(&f);
    let log = move_hooks::log(&[f.root()]);
    let planned = f.workspace.plan_move(&class, &rename(&f));
    assert!(
        matches!(&planned, Ok(plan) if plan.arm() == MoveArm::Stable),
        "folders made in the root's volume: {:?}",
        planned.as_ref().map(MovePlan::arm)
    );
    assert_eq!(
        classified(&log),
        vec![(MoveArm::Stable, FILE.to_string())],
        "the plan is reached with its class"
    );
    drop((fed, log));

    // A folder made since lies in another volume: the tree changed.
    let f = unforced();
    let fed = feed_volume(&f, &all, &[], same);
    let class = classify(&f, TO).unwrap();
    drop(fed);
    made(&f);
    let _fed = feed_volume(&f, &all, &["archive/2026"], elsewhere);
    let planned = f.workspace.plan_move(&class, &rename(&f));
    assert!(
        matches!(
            planned,
            Err(ChanError::WriteConflict {
                current_mtime_ns: None
            })
        ),
        "a folder made in another volume: {:?}",
        planned.as_ref().map(MovePlan::arm)
    );
    assert_eq!(
        records(&f),
        Vec::<String>::new(),
        "a refused plan records nothing"
    );

    // The destination's folder was there when the class was found, and
    // lies in another volume by the plan.
    let f = unforced();
    made(&f);
    let fed = feed_volume(&f, &all, &[], same);
    let class = classify(&f, TO).unwrap();
    drop(fed);
    let covered = feed_volume(&f, &all, &["archive/2026"], elsewhere);
    let planned = f.workspace.plan_move(&class, &rename(&f));
    drop(covered);
    assert!(
        matches!(
            planned,
            Err(ChanError::WriteConflict {
                current_mtime_ns: None
            })
        ),
        "the destination's own folder in another volume: {:?}",
        planned.as_ref().map(MovePlan::arm)
    );

    // The read of a folder made since fails: an error, never a plan.
    let f = unforced();
    let fed = feed_volume(&f, &all, &[], same);
    let class = classify(&f, TO).unwrap();
    made(&f);
    let failed = move_hooks::fail_at(f.root(), "archive/2026", Point::DomainRead, 1);
    let planned = f.workspace.plan_move(&class, &rename(&f));
    drop((failed, fed));
    assert!(
        matches!(&planned, Err(error) if !matches!(error, ChanError::WriteConflict { .. })),
        "a read that fails in the plan: {:?}",
        planned.as_ref().map(MovePlan::arm)
    );

    // A read that fails while the class is found: an error, never a class.
    let f = unforced();
    let fed = feed_volume(&f, &all, &[], same);
    let failed = move_hooks::fail_at(f.root(), "", Point::DomainRead, 1);
    let class = classify(&f, TO);
    drop((failed, fed));
    assert!(
        class.is_err(),
        "a read that fails in the classifier: {:?}",
        class.as_ref().map(MoveClass::arm)
    );

    // Both names behind one same mount below the root: the fallback.
    let behind = |read: &RawDomain| match read.clone() {
        RawDomain::Linux {
            magic,
            fsid,
            subvol,
            dev,
            ino,
            ..
        } => RawDomain::Linux {
            magic,
            fsid,
            mount_id: Some(77),
            subvol,
            dev,
            ino,
        },
        other => other,
    };
    let f = unforced();
    let fed = feed_volume(&f, &all, &["notes", FILE], behind);
    let class = classify(&f, BESIDE).unwrap();
    assert_eq!(
        class.arm(),
        MoveArm::Fallback,
        "both names behind one nested mount"
    );
    let log = move_hooks::log(&[f.root()]);
    let rename = f.workspace.plan_rename(FILE, BESIDE, None, &|| false);
    let planned = f.workspace.plan_move(&class, &rename.unwrap()).unwrap();
    assert_eq!(
        (planned.arm(), classified(&log)),
        (
            MoveArm::Fallback,
            vec![(MoveArm::Fallback, FILE.to_string())]
        ),
        "a fallback class plans a move that takes no record"
    );
    drop((fed, log));

    // The source behind a mount the destination is not behind.
    let f = unforced();
    std::fs::create_dir(f.disk().join("archive")).unwrap();
    let _fed = feed_volume(&f, &all, &["notes", FILE], behind);
    let class = classify(&f, "archive/a.md");
    assert!(
        matches!(&class, Err(ChanError::Io(said)) if said.contains("different volumes")),
        "two names on two mounts: {:?}",
        class.as_ref().map(MoveClass::arm)
    );
}

#[test]
fn planning_rechecks_the_domain_above_the_nearest_existing_folder() {
    let f = fixture();
    std::fs::create_dir_all(f.disk().join("x/y")).unwrap();
    let to = "x/y/b.md";
    let class = MoveClass::classify(&f.workspace, FILE, to).unwrap();
    assert_eq!(class.ancestor, "x/y".len());
    let rename = f.workspace.plan_rename(FILE, to, None, &|| false).unwrap();
    let _changed = move_hooks::feed_domain(f.root(), "x", elsewhere(&root_domain(&f)));
    let answer = f.workspace.plan_move(&class, &rename);
    assert!(
        matches!(answer, Err(ChanError::WriteConflict { .. })),
        "{:?}",
        answer.as_ref().map(MovePlan::arm)
    );
}

#[cfg(unix)]
#[test]
fn planning_refuses_a_missing_or_replaced_destination_folder() {
    for replace in [false, true] {
        let f = fixture_with_archive(fixture());
        let folder = f.disk().join("archive");
        let aside = f.disk().join("aside");
        let _changed = at_reach(f.root(), Point::ObserveList, 1, move || {
            std::fs::rename(&folder, &aside).unwrap();
            if replace {
                std::fs::write(&folder, b"file").unwrap();
            }
        });
        let answer = plan(&f, FILE, "archive/b.md");
        assert!(f.disk().join("aside").is_dir());
        assert!(
            matches!(answer, Err(ChanError::WriteConflict { .. })),
            "replace={replace}: {:?}",
            answer.as_ref().map(MovePlan::arm)
        );
    }
}

#[test]
fn planning_requires_both_parent_numbers_on_the_roots_device() {
    let f = fixture_with_archive(fixture());
    for folder in ["notes", "archive"] {
        let number = number_at_path(&f.disk().join(folder));
        let other = move_hooks::number_unix(number.device().wrapping_add(1), 17);
        let _changed = move_hooks::feed_number(f.root(), folder, other);
        let answer = plan(&f, FILE, "archive/b.md");
        assert!(
            matches!(answer, Err(ChanError::WriteConflict { .. })),
            "{folder}: {:?}",
            answer.as_ref().map(MovePlan::arm)
        );
    }
}

#[test]
fn a_carried_source_seals_its_vouched_image_unless_the_file_proves() {
    let sha = hex(&Sha256::digest(TEXT));
    let sealed_source = |f: &Fixture, vouched: Landed| {
        let plan = stable(f, FILE, BESIDE);
        let evidence = plan
            .read_sources(&f.workspace, carrying(FILE, BESIDE, Some(vouched)))
            .unwrap_or_else(|error| panic!("reading the carried source: {error}"));
        let sealed = plan.seal(&f.workspace, evidence);
        let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
        let record = open_record(f, sealed.intent_id());
        let source = &record["sources"][0];
        (
            source["len"].clone(),
            source["sha256"].clone(),
            source["id"].clone(),
        )
    };

    // The file was written since it was vouched for: the image is sealed,
    // not the file as it reads now.
    let f = fixture();
    let (_, inode) = parts(number_at_path(&f.disk().join(FILE)));
    let vouched = f.observe(FILE).evidence().expect("the file is read");
    std::fs::write(f.disk().join(FILE), "written since\n").unwrap();
    assert_eq!(
        f.observe(FILE).against(&vouched),
        Proof::Unproved(Unproved::Bytes),
        "the file no longer proves its image"
    );
    assert_eq!(
        sealed_source(&f, vouched),
        (
            serde_json::json!(TEXT.len().to_string()),
            serde_json::json!(sha),
            serde_json::json!(inode)
        ),
        "a source that does not prove its image is sealed as the image"
    );

    // The file proves its image: it is sealed as it was read.
    let f = fixture();
    let (_, inode) = parts(number_at_path(&f.disk().join(FILE)));
    let vouched = f.observe(FILE).evidence().expect("the file is read");
    assert_eq!(f.observe(FILE).against(&vouched), Proof::Proved);
    assert_eq!(
        sealed_source(&f, vouched),
        (
            serde_json::json!(TEXT.len().to_string()),
            serde_json::json!(sha),
            serde_json::json!(inode)
        ),
        "a source that proves its image is sealed as it was read"
    );

    // An image the file does not prove, and that names another root: it is
    // of no entry of this workspace, and nothing is sealed as it.
    let f = fixture();
    let mut vouched = f.observe(FILE).evidence().expect("the file is read");
    let root = vouched.root.as_mut().expect("the image names its root");
    root.root_id = "0".to_string();
    let plan = stable(&f, FILE, BESIDE);
    let read = plan.read_sources(&f.workspace, carrying(FILE, BESIDE, Some(vouched)));
    assert!(
        matches!(&read, Err(ChanError::Io(said)) if said.contains("not of an entry of this workspace root")),
        "an image of another root is not carried: {:?}",
        read.as_ref().map(|_| "read")
    );
    assert_eq!(records(&f), Vec::<String>::new(), "no record is written");
}

/// The folder move of the bound test: `notes`, with the fixture's file and
/// `files` more beside it, to `papers`.
const PAPERS: &str = "papers";

/// The manifest of the move of `notes` to `papers` that represents each of
/// `names` in it as a document with no history, and carries one store
/// record whose recorded path is `token`.
fn papers_manifest(names: &[String], token: String) -> MoveManifest {
    let source = |name: &String| MoveSource {
        path: format!("notes/{name}"),
        new_path: format!("{PAPERS}/{name}"),
        kind: SourceKind::Document,
        state: SourceState::Dirty,
        vouched: None,
    };
    let first = names.first().expect("a file is represented");
    MoveManifest {
        sources: names.iter().map(source).collect(),
        files: vec![MovedPart {
            path: format!("notes/{first}"),
            new_path: format!("{PAPERS}/{first}"),
            part: PartKind::Document,
            before: ([1; 32], 1),
            after: ([2; 32], 2),
            old_token: Some(token),
        }],
        ..MoveManifest::default()
    }
}

/// A fixture whose `notes` holds forty files, with their names, sorted.
fn fixture_of_forty() -> (Fixture, Vec<String>) {
    let f = fixture();
    let mut names = vec!["a.md".to_string()];
    for at in 0..39 {
        let name = format!("f{at:02}.md");
        std::fs::write(f.disk().join("notes").join(&name), "text\n").unwrap();
        names.push(name);
    }
    names.sort();
    (f, names)
}

#[test]
fn a_plan_whose_records_could_pass_the_bound_is_refused_before_any_record() {
    // How long the open record of the move is with nothing in its token,
    // from the record a seal writes.
    let (f, names) = fixture_of_forty();
    let plan = stable(&f, "notes", PAPERS);
    let evidence = plan
        .read_sources(&f.workspace, papers_manifest(&names, String::new()))
        .unwrap_or_else(|error| panic!("reading the sources of a small move: {error}"));
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
    let record = store_root(&f).join(format!("moves/{}.json", sealed.intent_id()));
    let small = std::fs::metadata(&record).unwrap().len();

    // The same move with a token that brings its open record to 4 KiB
    // under the bound. Each of its forty represented paths adds more than
    // 200 bytes to a held envelope of it (its two paths, its phase and a
    // draft with an id and a digest), which then passes the bound.
    let (f, names) = fixture_of_forty();
    let room = RECOVERY_RECORD_LIMIT - small - 4096;
    let token = "t".repeat(usize::try_from(room).unwrap());
    let plan = stable(&f, "notes", PAPERS);
    let refused = plan.read_sources(&f.workspace, papers_manifest(&names, token));
    // What is refused is the longest record. The envelope is that one, and
    // it passes the bound by less than its forty paths add to it: the open
    // record it holds is within the bound.
    assert!(
        matches!(
            &refused,
            Err(ChanError::WriteTooLarge { size, limit, .. })
                if *limit == RECOVERY_RECORD_LIMIT && *size > *limit && *size < *limit + 40 * 200
        ),
        "a move whose held envelope alone would pass the bound is refused: {:?}",
        refused
            .as_ref()
            .map(|_| "read")
            .map_err(|error| error.to_string())
    );
    assert_eq!(
        records(&f),
        Vec::<String>::new(),
        "the store holds nothing of the refused move"
    );
}

#[test]
fn reading_the_sources_writes_nothing_and_stale_evidence_is_refused() {
    let tree = |f: &Fixture| {
        (
            names_in(f.disk()),
            names_in(&f.disk().join("notes")),
            records(f),
        )
    };

    // The read step, and the evidence dropped.
    let f = fixture();
    let plan = stable(&f, FILE, BESIDE);
    let before = tree(&f);
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let evidence = plan
        .read_sources(&f.workspace, carrying(FILE, BESIDE, None))
        .unwrap();
    let reached = log.entries();
    assert!(
        reached.contains(&(Point::SourceLook, FILE.to_string())),
        "the represented file is observed: {reached:?}"
    );
    let stages: Vec<_> = reached
        .iter()
        .filter(|(point, _)| matches!(point, Point::Store(_)))
        .collect();
    assert!(
        stages.is_empty(),
        "the read step reaches no store stage: {stages:?}"
    );
    assert_eq!(tree(&f), before, "the read step makes nothing");
    drop(evidence);
    assert_eq!(tree(&f), before, "evidence that is dropped leaves nothing");
    drop(log);

    // The source is another file by the seal.
    let f = fixture();
    let plan = stable(&f, FILE, BESIDE);
    let evidence = plan
        .read_sources(&f.workspace, carrying(FILE, BESIDE, None))
        .unwrap();
    let source = f.disk().join(FILE);
    let swapped = f.disk().join("swapped.md");
    std::fs::write(&swapped, TEXT).unwrap();
    std::fs::rename(&swapped, &source).unwrap();
    let before = tree(&f);
    let sealed = plan.seal(&f.workspace, evidence);
    assert!(
        matches!(
            sealed,
            Err(MoveFault::Unsealed(ChanError::WriteConflict { .. }))
        ),
        "a source replaced since it was planned is not sealed: {}",
        answered(&sealed)
    );
    assert_eq!(tree(&f), before, "the refused seal writes nothing");

    // The source's folder is another directory by the seal, the very file
    // under the same name in it.
    let f = fixture();
    let plan = stable(&f, FILE, BESIDE);
    let evidence = plan
        .read_sources(&f.workspace, carrying(FILE, BESIDE, None))
        .unwrap();
    let (notes, aside) = (f.disk().join("notes"), f.disk().join("aside"));
    std::fs::rename(&notes, &aside).unwrap();
    std::fs::create_dir(&notes).unwrap();
    std::fs::rename(aside.join("a.md"), notes.join("a.md")).unwrap();
    let before = tree(&f);
    let sealed = plan.seal(&f.workspace, evidence);
    assert!(
        matches!(
            sealed,
            Err(MoveFault::Unsealed(ChanError::WriteConflict { .. }))
        ),
        "a source whose folder was replaced since it was planned is not sealed: {}",
        answered(&sealed)
    );
    assert_eq!(tree(&f), before, "the refused seal writes nothing");

    // A represented file under the moved folder is edited after the read:
    // the folder is sealed, with the file as it was read.
    let f = fixture();
    let plan = stable(&f, "notes", PAPERS);
    let manifest = MoveManifest {
        sources: carrying(FILE, "papers/a.md", None).sources,
        ..MoveManifest::default()
    };
    let evidence = plan.read_sources(&f.workspace, manifest).unwrap();
    std::fs::write(f.disk().join(FILE), "edited after the read\n").unwrap();
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the folder was not sealed: {fault:?}"));
    let record = open_record(&f, sealed.intent_id());
    assert_eq!(
        (
            &record["sources"][0]["len"],
            &record["sources"][0]["sha256"]
        ),
        (
            &serde_json::json!(TEXT.len().to_string()),
            &serde_json::json!(hex(&Sha256::digest(TEXT)))
        ),
        "a represented file edited after its read is sealed as it was read"
    );

    // A manifest that renames an entry of the store where it stands that
    // holds no part of the move, or takes the root of the histories
    // through a name between while the root's two names are in two
    // directories or while it declares no history: refused before
    // anything is read.
    let alias = MoveAlias {
        from: "v1/documents/notes/a.md.json".to_string(),
        to: "v1/documents/notes/b.md.json".to_string(),
    };
    let elsewhere = "papers/a.md";
    let renaming = [
        (
            BESIDE,
            MoveManifest {
                aliases: vec![alias],
                ..carrying(FILE, BESIDE, None)
            },
            "where it stands",
        ),
        (
            elsewhere,
            MoveManifest {
                lineage_tmp: true,
                ..carrying(FILE, elsewhere, None)
            },
            "through a name on its way",
        ),
        (
            BESIDE,
            MoveManifest {
                lineage_tmp: true,
                sources: carrying(FILE, BESIDE, None).sources,
                ..MoveManifest::default()
            },
            "declares no history",
        ),
    ];
    for (to, manifest, why) in renaming {
        let f = fixture();
        std::fs::create_dir(f.disk().join("papers")).unwrap();
        let plan = stable(&f, FILE, to);
        let log = move_hooks::log(&[f.root()]);
        let read = plan.read_sources(&f.workspace, manifest);
        assert!(
            matches!(&read, Err(ChanError::Io(said)) if said.contains(why)),
            "a manifest that declares a rename in the store is refused for it ({why}): {:?}",
            read.as_ref().map(|_| "read")
        );
        let looked = reached_at(&log.entries(), Point::SourceLook, |_| true);
        assert_eq!(looked, None, "nothing is read for a refused manifest");
        assert_eq!(records(&f), Vec::<String>::new(), "no record is written");
    }

    // Evidence read for another plan of the same move.
    let f = fixture();
    let other = stable(&f, FILE, BESIDE);
    let evidence = other
        .read_sources(&f.workspace, carrying(FILE, BESIDE, None))
        .unwrap();
    let plan = stable(&f, FILE, BESIDE);
    let before = tree(&f);
    let sealed = plan.seal(&f.workspace, evidence);
    assert!(
        matches!(sealed, Err(MoveFault::Unsealed(_))),
        "evidence read for another plan is refused: {}",
        answered(&sealed)
    );
    assert_eq!(tree(&f), before, "the refused seal writes nothing");
}

#[test]
fn only_a_stored_case_change_is_planned_case_only() {
    // A plan that takes no record: it is the fallback's, it reads no
    // source, and the store holds nothing after it.
    #[track_caller]
    fn assert_unrecorded(f: &Fixture, to: &str, class: MoveArm, arm: &str) {
        let plan = planned(f, FILE, to, class, MoveArm::Fallback);
        assert_eq!(plan.reserved(), Vec::<String>::new(), "{arm}");
        let read = plan.read_sources(&f.workspace, MoveManifest::default());
        assert!(read.is_err(), "{arm}: the plan reads no source");
        assert_eq!(records(f), Vec::<String>::new(), "{arm}: no record");
    }

    // A hard link to the source.
    #[cfg(unix)]
    {
        let f = fixture();
        if !folds(&f) {
            std::fs::hard_link(f.disk().join(FILE), f.disk().join("notes/A.md")).unwrap();
            assert_unrecorded(
                &f,
                "notes/A.md",
                MoveArm::Stable,
                "a hard link to the source",
            );
        }
    }
    // The source's folder spelled in another case, the name unchanged.
    #[cfg(unix)]
    {
        let f = fixture();
        if !folds(&f) {
            std::os::unix::fs::symlink("notes", f.disk().join("Notes")).unwrap();
            assert_unrecorded(
                &f,
                "Notes/a.md",
                MoveArm::Fallback,
                "the folder in another case",
            );
        }
    }
    // The same path.
    let f = fixture();
    assert_unrecorded(&f, FILE, MoveArm::Stable, "the same path");

    // A move fed as a change of the stored case, in one folder.
    let f = fixture();
    let _fed = move_hooks::feed_case_only(f.root(), FILE);
    let plan = stable(&f, FILE, "notes/A.md");
    let reserved = plan.reserved();
    let private = reserved.first().cloned().unwrap_or_default();
    let leaf = private.strip_prefix("notes/").unwrap_or("");
    assert!(
        fs_ops::is_made_temp_name(leaf),
        "a change of case reserves its private name in the source's folder: {reserved:?}"
    );
    let names = if cfg!(unix) { 3 } else { 1 };
    assert_eq!(reserved.len(), names, "{reserved:?}");
}

/// The fixture with the folder `archive` beside `notes`.
fn fixture_with_archive(f: Fixture) -> Fixture {
    std::fs::create_dir(f.disk().join("archive")).unwrap();
    f
}

/// The move of `from` to `to` must be planned once, with the stable class,
/// as a move that takes no record: no name reserved, no source read and no
/// record written. Answers every point the plan reached.
#[track_caller]
fn assert_takes_no_record(f: &Fixture, from: &str, to: &str, arm: &str) -> Vec<(Point, String)> {
    let log = move_hooks::log(&[f.root()]);
    let answer = plan(f, from, to);
    assert!(
        matches!(&answer, Ok(plan) if plan.arm() == MoveArm::Fallback),
        "{arm}: the plan takes no record: {:?}",
        answer.as_ref().map(MovePlan::arm)
    );
    assert_eq!(
        classified(&log),
        vec![(MoveArm::Stable, from.to_string())],
        "{arm}: the move is planned once, with the stable class"
    );
    let reached = log.entries();
    let Ok(plan) = answer else {
        return reached;
    };
    assert_eq!(plan.reserved(), Vec::<String>::new(), "{arm}");
    let read = plan.read_sources(&f.workspace, carrying(from, to, None));
    assert!(read.is_err(), "{arm}: the plan reads no source");
    assert_eq!(records(f), Vec::<String>::new(), "{arm}: no record");
    reached
}

/// A plan that reached `reached` must have synced no folder.
#[track_caller]
fn assert_nothing_synced(reached: &[(Point, String)], arm: &str) {
    let synced = reached_at(reached, Point::ParentChainSync, |_| true);
    assert_eq!(synced, None, "{arm}: nothing is synced");
}

/// Rename `stored` to `respelled`, two paths of the fixture's tree, the
/// first time the listing that looks for the name at `item` is reached:
/// what another program does between a walk to a name and its listing.
#[cfg(unix)]
fn respelling_at_its_listing(
    f: &Fixture,
    item: &'static str,
    stored: &str,
    respelled: &str,
) -> move_hooks::Observing {
    let root = f.root().to_path_buf();
    let (stored, respelled) = (f.disk().join(stored), f.disk().join(respelled));
    let listings = AtomicUsize::new(0);
    move_hooks::observe(move |reached| {
        let listed =
            reached.scope == root && reached.point == Point::ObserveList && reached.item == item;
        if listed && listings.fetch_add(1, Ordering::SeqCst) == 0 {
            std::fs::rename(&stored, &respelled)?;
        }
        Ok(())
    })
}

/// The folder `folder` of the fixture's tree must list `now` and no
/// longer `before`: the name was respelled while a move was planned.
#[cfg(unix)]
#[track_caller]
fn assert_respelled(f: &Fixture, folder: &str, now: &str, before: &str) {
    let names = names_in(&f.disk().join(folder));
    assert!(
        names.contains(&now.to_string()) && !names.contains(&before.to_string()),
        "{before} was respelled as {now} while the move was planned: {names:?}"
    );
}

/// On a volume that holds two spellings of one name equal, a move one of
/// whose paths is given in another spelling than the stored one takes no
/// record, whatever the move is; `fixture` answers a fresh fixture on such
/// a volume, with the folder `archive`.
fn respelled_paths_take_no_record(fixture: impl Fn() -> Fixture) {
    let f = fixture();
    for path in ["notes/A.md", "Notes/a.md"] {
        assert_saw(&f.observe(path), Saw::Unproved(Unproved::Spelling), path);
    }
    drop(stable(&f, FILE, "archive/a.md"));

    // The destination's folder.
    let arm = "into a folder spelled another way";
    let f = fixture();
    let reached = assert_takes_no_record(&f, FILE, "Archive/a.md", arm);
    assert_nothing_synced(&reached, arm);

    let arm = "to another name of the source's folder, spelled another way";
    let f = fixture();
    let reached = assert_takes_no_record(&f, FILE, "Notes/b.md", arm);
    assert_nothing_synced(&reached, arm);

    let arm = "a change of the name's case through a folder spelled another way";
    let f = fixture();
    let reached = assert_takes_no_record(&f, FILE, "Notes/A.md", arm);
    assert_nothing_synced(&reached, arm);

    // The source.
    let f = fixture();
    assert_takes_no_record(
        &f,
        "Notes/a.md",
        "archive/a.md",
        "out of a folder spelled another way",
    );

    let f = fixture();
    assert_takes_no_record(
        &f,
        "notes/A.md",
        "archive/a.md",
        "a source whose name is spelled another way",
    );
}

#[test]
fn a_path_spelled_another_way_than_stored_takes_no_record() {
    const TO: &str = "archive/a.md";

    // Both paths are listed by the names they are given by: the move is
    // recorded.
    let f = fixture_with_archive(fixture());
    drop(stable(&f, FILE, TO));

    // A terminal name respelled before listing can still resolve on a
    // folding volume. Otherwise its disappearance is a conflict.
    #[cfg(unix)]
    {
        let check_terminal = |f: &Fixture, arm: &str| {
            if folds(f) {
                assert_takes_no_record(f, FILE, TO, arm);
            } else {
                assert!(
                    matches!(plan(f, FILE, TO), Err(ChanError::WriteConflict { .. })),
                    "{arm}"
                );
            }
        };
        let arm = "the destination's folder listed only in another spelling";
        let f = fixture_with_archive(fixture());
        let respelling = respelling_at_its_listing(&f, "archive", "archive", "Archive");
        let log = move_hooks::log(&[f.root()]);
        check_terminal(&f, arm);
        drop(respelling);
        assert_nothing_synced(&log.entries(), arm);
        assert_respelled(&f, "", "Archive", "archive");

        let arm = "the source's folder listed only in another spelling";
        let f = fixture_with_archive(fixture());
        let respelling = respelling_at_its_listing(&f, "notes", "notes", "Notes");
        assert_takes_no_record(&f, FILE, TO, arm);
        drop(respelling);
        assert_respelled(&f, "", "Notes", "notes");

        let arm = "the source's name listed only in another spelling";
        let f = fixture_with_archive(fixture());
        let respelling = respelling_at_its_listing(&f, FILE, FILE, "notes/A.md");
        check_terminal(&f, arm);
        drop(respelling);
        assert_respelled(&f, "notes", "A.md", "a.md");
    }

    // The destination's folder cannot be observed: an error, never a plan.
    let f = fixture_with_archive(fixture());
    let failed = move_hooks::fail_at(f.root(), "archive", Point::ObserveList, 1);
    let answer = plan(&f, FILE, TO);
    drop(failed);
    assert!(
        answer.is_err(),
        "a destination folder that cannot be observed: {:?}",
        answer.as_ref().map(MovePlan::arm)
    );
    assert_eq!(records(&f), Vec::<String>::new(), "no record is written");

    // A volume that holds two spellings of one name equal.
    let test = "a_path_spelled_another_way_than_stored_takes_no_record";
    if let Some(base) = crate::workspace::casefold_test_dir(test) {
        respelled_paths_take_no_record(|| fixture_with_archive(fixture_under(&base)));
    }
    #[cfg(windows)]
    respelled_paths_take_no_record(|| fixture_with_archive(fixture()));
}

#[test]
fn a_source_outside_the_roots_device_is_never_sealed() {
    let f = fixture();
    let plan = stable(&f, FILE, BESIDE);
    let read = plan.read_sources(&f.workspace, carrying(FILE, BESIDE, None));
    assert!(read.is_ok(), "the file on the root's device is read");
    drop(read);

    let number = number_at_path(&f.disk().join(FILE));
    let (volume, id) = parts(number);
    let volume: u64 = volume.parse().unwrap();
    #[cfg(unix)]
    let elsewhere = move_hooks::number_unix(volume + 1, id.parse().unwrap());
    #[cfg(windows)]
    let elsewhere = {
        let mut bytes = [0u8; 16];
        for (byte, pair) in bytes.iter_mut().zip(id.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
        }
        move_hooks::number_of_id_info(volume + 1, bytes)
    };
    let _fed = move_hooks::feed_number(f.root(), FILE, elsewhere);
    let read = plan.read_sources(&f.workspace, carrying(FILE, BESIDE, None));
    assert!(
        matches!(&read, Err(ChanError::Io(said)) if said.contains("not on the device")),
        "a represented file on another device is never sealed: {:?}",
        read.as_ref().map(|_| "read")
    );
    assert_eq!(records(&f), Vec::<String>::new(), "no record is written");
}

/// Where a point, with an item that satisfies `of`, was first reached in
/// `entries`.
fn reached_at(
    entries: &[(Point, String)],
    point: Point,
    of: impl Fn(&str) -> bool,
) -> Option<usize> {
    entries
        .iter()
        .position(|(reached, item)| *reached == point && of(item))
}

#[test]
fn a_sealed_move_unwinds_to_nothing() {
    use crate::sidecar_store::stages::Stage;
    let source_of = |f: &Fixture| {
        let source = f.disk().join(FILE);
        (std::fs::read(&source).unwrap(), number_at_path(&source))
    };
    #[track_caller]
    fn sealed_beside(f: &Fixture) -> SealedMove {
        let (_, sealed) = seal_beside(f);
        sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"))
    }

    // A sealed move is unwound: nothing of it is left.
    let f = fixture();
    let source = source_of(&f);
    let sealed = sealed_beside(&f);
    let record = format!("moves/{}.json", sealed.intent_id());
    assert_eq!(records(&f), vec![record.clone()], "the move is sealed");
    #[cfg(unix)]
    assert_eq!(
        names_in(&f.disk().join("notes")).len(),
        2,
        "the seal made its placeholder beside the source"
    );
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let unwound = sealed.unwind(&f.workspace);
    let reached = log.entries();
    drop(log);
    assert!(unwound.is_ok(), "the unwind: {}", answered(&unwound));
    assert_eq!(records(&f), Vec::<String>::new(), "no record is left");
    assert_eq!(
        names_in(&f.disk().join("notes")),
        vec!["a.md".to_string()],
        "no placeholder is left"
    );
    assert!(no_intents(&f), "the store answers no move");
    assert_eq!(source_of(&f), source, "the source is as it was");
    let synced = reached_at(&reached, Point::PlaceholderRemoveSync, |item| {
        item == "notes"
    });
    let removed = reached_at(&reached, Point::Store(Stage::DropReread), |item| {
        item == record
    });
    assert!(
        matches!((synced, removed), (Some(synced), Some(removed)) if synced < removed),
        "the source's folder is synced before the record is read to be removed: {reached:?}"
    );

    // The sync of the source's folder fails: the record stays, and the
    // same call again ends the move.
    let f = fixture();
    let sealed = sealed_beside(&f);
    let record = format!("moves/{}.json", sealed.intent_id());
    let failed = move_hooks::fail_at(f.root(), "", Point::PlaceholderRemoveSync, 1);
    let unwound = sealed.unwind(&f.workspace);
    drop(failed);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "a failed sync leaves the unwind uncertain: {}",
        answered(&unwound)
    );
    assert_eq!(records(&f), vec![record], "the record is still at its name");
    let Err(MoveFault::Uncertain { sealed, .. }) = unwound else {
        return;
    };
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        unwound.is_ok(),
        "the same call again: {}",
        answered(&unwound)
    );
    assert_eq!(records(&f), Vec::<String>::new(), "no record is left");
    assert_eq!(
        names_in(&f.disk().join("notes")),
        vec!["a.md".to_string()],
        "no placeholder is left"
    );

    // A seal whose record's directory sync failed is uncertain: its
    // unwind removes the record.
    let f = fixture();
    let failed = move_hooks::fail_at(&store_root(&f), "moves", Point::Store(Stage::NewDirSync), 1);
    let (_, sealed) = seal_beside(&f);
    drop(failed);
    assert!(
        matches!(sealed, Err(MoveFault::Uncertain { .. })),
        "a record whose directory was not synced: {}",
        answered(&sealed)
    );
    assert_eq!(records(&f).len(), 1, "the record may be at its name");
    let Err(MoveFault::Uncertain { sealed, .. }) = sealed else {
        return;
    };
    let unwound = sealed.unwind(&f.workspace);
    assert!(unwound.is_ok(), "the unwind: {}", answered(&unwound));
    assert_eq!(records(&f), Vec::<String>::new(), "no record is left");
    assert_eq!(
        names_in(&f.disk().join("notes")),
        vec!["a.md".to_string()],
        "nothing is left beside the source"
    );

    // The source is gone: the entry is at no name the move knows, and
    // nothing is removed.
    let f = fixture();
    let sealed = sealed_beside(&f);
    let record = format!("moves/{}.json", sealed.intent_id());
    std::fs::remove_file(f.disk().join(FILE)).unwrap();
    let left = names_in(&f.disk().join("notes"));
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "a move whose source is gone is not unwound: {}",
        answered(&unwound)
    );
    assert_eq!(records(&f), vec![record], "the record stays");
    assert_eq!(
        names_in(&f.disk().join("notes")),
        left,
        "the placeholder stays"
    );
    #[cfg(unix)]
    assert_eq!(left.len(), 1, "the placeholder is what is left: {left:?}");

    // The destination's folder is another directory by the unwind.
    let f = fixture();
    std::fs::create_dir(f.disk().join("archive")).unwrap();
    let (_, sealed) = seal_to(&f, "archive/a.md");
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
    let record = format!("moves/{}.json", sealed.intent_id());
    std::fs::rename(f.disk().join("archive"), f.disk().join("aside")).unwrap();
    std::fs::create_dir(f.disk().join("archive")).unwrap();
    let left = names_in(&f.disk().join("notes"));
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "a move whose destination folder was replaced is not unwound: {}",
        answered(&unwound)
    );
    assert_eq!(
        (records(&f), names_in(&f.disk().join("notes"))),
        (vec![record], left),
        "the record and the placeholder are as they were"
    );

    // The same for a folder, whose move seals no probe name in the
    // destination's folder.
    let f = fixture();
    std::fs::create_dir(f.disk().join("archive")).unwrap();
    let plan = stable(&f, "notes", "archive/notes");
    let manifest = MoveManifest {
        sources: carrying(FILE, "archive/notes/a.md", None).sources,
        ..MoveManifest::default()
    };
    let evidence = plan.read_sources(&f.workspace, manifest).unwrap();
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the folder was not sealed: {fault:?}"));
    let record = format!("moves/{}.json", sealed.intent_id());
    std::fs::rename(f.disk().join("archive"), f.disk().join("aside")).unwrap();
    std::fs::create_dir(f.disk().join("archive")).unwrap();
    let standing = |f: &Fixture| {
        let names = |folder: &str| names_in(&f.disk().join(folder));
        (records(f), names(""), names("notes"), names("archive"))
    };
    let left = standing(&f);
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "a folder's move whose destination folder was replaced is not unwound: {}",
        answered(&unwound)
    );
    assert_eq!(
        standing(&f),
        left,
        "the record and both folders are as they were"
    );
    assert_eq!(left.0, vec![record], "the record is at its name");

    // The source is another file by the unwind's second look at it.
    let f = fixture();
    let sealed = sealed_beside(&f);
    let record = format!("moves/{}.json", sealed.intent_id());
    let swapping = at_reach(f.root(), Point::PlaceholderRemoveSync, 1, {
        let (source, other) = (f.disk().join(FILE), f.disk().join("other.md"));
        move || {
            std::fs::write(&other, "another\n").unwrap();
            std::fs::rename(&other, &source).unwrap();
        }
    });
    let unwound = sealed.unwind(&f.workspace);
    drop(swapping);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "a source replaced while its move is unwound: {}",
        answered(&unwound)
    );
    assert_eq!(records(&f), vec![record], "the record is still at its name");

    #[cfg(unix)]
    {
        // The sync of the probe name's folder fails: the record stays, and
        // the same call again ends the move.
        let f = fixture();
        let sealed = sealed_beside(&f);
        let record = format!("moves/{}.json", sealed.intent_id());
        let failed = move_hooks::fail_at(f.root(), "", Point::ProbeRemoveSync, 1);
        let unwound = sealed.unwind(&f.workspace);
        drop(failed);
        assert!(
            matches!(unwound, Err(MoveFault::Uncertain { .. })),
            "a failed sync of the probe name's folder: {}",
            answered(&unwound)
        );
        assert_eq!(records(&f), vec![record], "the record is still at its name");
        let Err(MoveFault::Uncertain { sealed, .. }) = unwound else {
            return;
        };
        let unwound = sealed.unwind(&f.workspace);
        assert!(
            unwound.is_ok(),
            "the same call again: {}",
            answered(&unwound)
        );
        assert_eq!(records(&f), Vec::<String>::new(), "no record is left");

        // An entry takes the probe name while the folders are synced.
        let f = fixture();
        let (reserved, sealed) = seal_beside(&f);
        let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
        let record = format!("moves/{}.json", sealed.intent_id());
        let probe = f
            .disk()
            .join(reserved.get(1).expect("a probe name is reserved"));
        let planting = at_reach(f.root(), Point::PlaceholderRemoveSync, 1, {
            let probe = probe.clone();
            move || std::fs::write(&probe, b"theirs").unwrap()
        });
        let unwound = sealed.unwind(&f.workspace);
        drop(planting);
        assert!(
            matches!(unwound, Err(MoveFault::Uncertain { .. })),
            "an entry at the probe name after its folder's sync: {}",
            answered(&unwound)
        );
        assert_eq!(
            (records(&f), std::fs::read(&probe).unwrap()),
            (vec![record], b"theirs".to_vec()),
            "the record is still at its name, and the entry is kept"
        );

        // Another program's file has the placeholder's name.
        let f = fixture();
        let (reserved, sealed) = seal_beside(&f);
        let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
        let record = format!("moves/{}.json", sealed.intent_id());
        let private = f
            .disk()
            .join(reserved.first().expect("a private name is reserved"));
        let theirs = f.disk().join("theirs.md");
        std::fs::write(&theirs, b"theirs").unwrap();
        std::fs::rename(&theirs, &private).unwrap();
        let number = number_at_path(&private);
        let unwound = sealed.unwind(&f.workspace);
        assert!(
            matches!(unwound, Err(MoveFault::Uncertain { .. })),
            "a file that is not the placeholder at its name: {}",
            answered(&unwound)
        );
        assert_eq!(
            (
                records(&f),
                std::fs::read(&private).unwrap(),
                number_at_path(&private)
            ),
            (vec![record], b"theirs".to_vec(), number),
            "the record stays, and the file keeps its bytes and its number"
        );

        // Another program's file takes the placeholder's name after the
        // unwind looked at it, before the placeholder is removed.
        let f = fixture();
        let (reserved, sealed) = seal_beside(&f);
        let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
        let record = format!("moves/{}.json", sealed.intent_id());
        let private = f
            .disk()
            .join(reserved.first().expect("a private name is reserved"));
        let theirs = f.disk().join("theirs.md");
        std::fs::write(&theirs, b"theirs").unwrap();
        let number = number_at_path(&theirs);
        let replacing = at_reach(f.root(), Point::PlaceholderRemove, 1, {
            let private = private.clone();
            move || std::fs::rename(&theirs, &private).unwrap()
        });
        let unwound = sealed.unwind(&f.workspace);
        drop(replacing);
        assert!(
            matches!(unwound, Err(MoveFault::Uncertain { .. })),
            "a file that took the placeholder's name before its removal: {}",
            answered(&unwound)
        );
        let held = FileNumber::at_path(&private).ok().flatten();
        assert_eq!(
            (
                records(&f),
                std::fs::read(&private).ok(),
                held.map(|(held, _)| held)
            ),
            (vec![record], Some(b"theirs".to_vec()), Some(number)),
            "the record stays, and the file keeps its name, its bytes and its number"
        );
    }
}

#[test]
fn a_move_is_owned_by_one_value_while_that_value_lives() {
    // While the sealed value lives its move is given to no other, and once
    // the value is dropped the move can be owned.
    let f = fixture();
    let store = f.workspace.move_store().unwrap();
    let (_, sealed) = seal_beside(&f);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
    let id = sealed.intent_id().to_string();
    assert!(
        store.own(&id).is_none(),
        "a sealed move is owned by its value"
    );
    drop(sealed);
    assert!(
        store.own(&id).is_some(),
        "a move whose value was dropped can be owned"
    );

    // An unwind that ends the move ends its ownership.
    let f = fixture();
    let store = f.workspace.move_store().unwrap();
    let (_, sealed) = seal_beside(&f);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
    let id = sealed.intent_id().to_string();
    assert!(
        store.own(&id).is_none(),
        "a sealed move is owned by its value"
    );
    let unwound = sealed.unwind(&f.workspace);
    assert!(unwound.is_ok(), "the unwind: {}", answered(&unwound));
    assert!(store.own(&id).is_some(), "an unwound move can be owned");

    // A seal that ended its own move ends its ownership: the move is the
    // one whose record the seal wrote.
    #[cfg(unix)]
    {
        use crate::move_hooks::Transition;
        let f = fixture();
        let store = f.workspace.move_store().unwrap();
        let log = move_hooks::log(&[&store_root(&f)]);
        let failed = move_hooks::fail_at(f.root(), "", Point::PlaceholderCreate, 1);
        let (_, sealed) = seal_beside(&f);
        drop(failed);
        assert!(
            matches!(sealed, Err(MoveFault::Unsealed(_))),
            "a seal whose placeholder cannot be made: {}",
            answered(&sealed)
        );
        let written = log.entries().into_iter().find_map(|(point, item)| {
            (point == Point::Durable(Transition::Sealed)).then_some(item)
        });
        let id = written
            .as_deref()
            .and_then(|record| record.strip_prefix("moves/"))
            .and_then(|name| name.strip_suffix(".json"));
        assert!(
            id.is_some_and(|id| store.own(id).is_some()),
            "the move of a seal that ended itself can be owned: {written:?}"
        );
    }
}

#[test]
fn the_sequence_and_the_pending_names_never_go_back() {
    let f = fixture();
    std::fs::write(f.disk().join("notes/c.md"), "gamma\n").unwrap();
    let store = f.workspace.move_store().unwrap();
    let early = store.scan();

    let (reserved, sealed) = seal_beside(&f);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
    let order = open_record(&f, sealed.intent_id())["order"].clone();
    let order: u64 = order.as_str().unwrap().parse().unwrap();

    // A pass that scanned before the seal merges what it read after it.
    store.merge(&early);

    let private = reserved.first().cloned().unwrap_or_default();
    let fed = private
        .strip_prefix("notes/")
        .map(|leaf| move_hooks::feed_name(f.root(), leaf));
    let plan = stable(&f, "notes/c.md", "notes/d.md");
    drop(fed);
    let next = plan.reserved();
    if cfg!(unix) {
        assert!(
            !private.is_empty() && !next.contains(&private),
            "a name a sealed move holds is not reserved again: {private} in {next:?}"
        );
    }
    let evidence = plan
        .read_sources(&f.workspace, carrying("notes/c.md", "notes/d.md", None))
        .unwrap();
    let second = plan.seal(&f.workspace, evidence);
    let second = second.unwrap_or_else(|fault| panic!("the move was not sealed: {fault:?}"));
    assert_eq!(
        open_record(&f, second.intent_id())["order"],
        (order + 1).to_string(),
        "the next move is sealed one above the last, whatever was merged since"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_witness_amendment_never_strands_the_placeholder() {
    use crate::sidecar_store::stages::Stage;
    let swap_sync = Point::Store(Stage::SwapDirSync);
    let nothing_left = |f: &Fixture, arm: &str| {
        assert_eq!(records(f), Vec::<String>::new(), "{arm}: no record");
        assert_eq!(
            names_in(&f.disk().join("notes")),
            vec!["a.md".to_string()],
            "{arm}: no placeholder"
        );
    };

    // The amendment's directory sync fails once: the same call again
    // proves the record, and the move is sealed with its witness.
    let f = fixture();
    let failed = move_hooks::fail_at(&store_root(&f), "moves", swap_sync, 1);
    let (reserved, sealed) = seal_beside(&f);
    drop(failed);
    assert!(
        sealed.is_ok(),
        "a sync that fails once: {}",
        answered(&sealed)
    );
    let Ok(sealed) = sealed else { return };
    let private = reserved
        .first()
        .cloned()
        .expect("a private name is reserved");
    let (_, placeholder) = parts(number_at_path(&f.disk().join(&private)));
    assert_eq!(
        open_record(&f, sealed.intent_id())["placeholder"]["id"],
        placeholder,
        "the record witnesses the placeholder at {private}"
    );

    // The amendment can be neither synced nor proved: the seal ends its
    // own move, and nothing is left.
    let f = fixture();
    let prove_sync = Point::Store(Stage::ProveDirSync);
    let failed = failing(&store_root(&f), &[swap_sync, prove_sync]);
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let (_, sealed) = seal_beside(&f);
    let reached = log.entries();
    drop((failed, log));
    assert!(
        matches!(sealed, Err(MoveFault::Unsealed(_))),
        "an amendment that is never proved: {}",
        answered(&sealed)
    );
    let synced = reached_at(&reached, Point::PlaceholderRemoveSync, |item| {
        item == "notes"
    });
    let removed = reached_at(&reached, Point::Store(Stage::DropReread), |item| {
        item.starts_with("moves/")
    });
    assert!(
        matches!((synced, removed), (Some(synced), Some(removed)) if synced < removed),
        "the placeholder's folder is synced before the record is read to be removed: {reached:?}"
    );
    nothing_left(&f, "the unwind in the same call");

    // The amendment is never written and the placeholder's removal fails:
    // the value handed back keeps the placeholder's handle, and unwinds.
    let f = fixture();
    let rename = failing(&store_root(&f), &[Point::Store(Stage::SwapRename)]);
    let removal = move_hooks::fail_at(f.root(), "", Point::PlaceholderRemove, 1);
    let (reserved, sealed) = seal_beside(&f);
    drop((rename, removal));
    assert!(
        matches!(sealed, Err(MoveFault::Uncertain { .. })),
        "a placeholder that could not be removed: {}",
        answered(&sealed)
    );
    let private = reserved
        .first()
        .cloned()
        .expect("a private name is reserved");
    assert!(
        f.disk().join(&private).exists(),
        "the placeholder is still at {private}"
    );
    let Err(MoveFault::Uncertain { sealed, .. }) = sealed else {
        return;
    };
    assert!(
        open_record(&f, sealed.intent_id())["placeholder"].is_null(),
        "the record witnesses no placeholder"
    );
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        unwound.is_ok(),
        "the value unwinds its own placeholder: {}",
        answered(&unwound)
    );
    nothing_left(&f, "the unwind of the value handed back");

    // The create fails with an error that says nothing of an occupant.
    let f = fixture();
    let failed = move_hooks::fail_at(f.root(), "", Point::PlaceholderCreate, 1);
    let (_, sealed) = seal_beside(&f);
    drop(failed);
    assert!(
        matches!(
            &sealed,
            Err(MoveFault::Unsealed(ChanError::Io(said))) if said.contains("PlaceholderCreate")
        ),
        "a create that fails: {}",
        answered(&sealed)
    );
    nothing_left(&f, "a create that fails");

    // The placeholder is made and its number cannot be read: it is left
    // with its record, for the value that holds its handle to remove.
    let f = fixture();
    let plan = stable(&f, FILE, BESIDE);
    let private = plan.reserved().first().cloned().expect("a private name");
    let unread = move_hooks::observe({
        let (root, private) = (f.root().to_path_buf(), private.clone());
        move |reached| {
            if reached.scope == root
                && reached.point == Point::NumberRead
                && reached.item == private
            {
                return Err(std::io::Error::other(
                    "a test fails the placeholder's number",
                ));
            }
            Ok(())
        }
    });
    let evidence = plan
        .read_sources(&f.workspace, carrying(FILE, BESIDE, None))
        .unwrap();
    let sealed = plan.seal(&f.workspace, evidence);
    drop(unread);
    assert!(
        matches!(sealed, Err(MoveFault::Uncertain { .. })),
        "a placeholder whose number cannot be read: {}",
        answered(&sealed)
    );
    assert!(
        f.disk().join(&private).exists() && records(&f).len() == 1,
        "the placeholder and its record are both left: {:?}",
        records(&f)
    );
    let Err(MoveFault::Uncertain { sealed, .. }) = sealed else {
        return;
    };
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        unwound.is_ok(),
        "the value unwinds the placeholder it made: {}",
        answered(&unwound)
    );
    nothing_left(&f, "the unwind after an unread number");
}

/// The points a publication reaches for the steps of its leg, in the order
/// reached, each with its item: the reads and observations it also reaches
/// are left out.
fn leg_steps(reached: &[(Point, String)]) -> Vec<(Point, String)> {
    let step = |point: &Point| {
        matches!(
            point,
            Point::LegTaken(_)
                | Point::NativeRename
                | Point::NativeSourceSync
                | Point::NativeDestSync
                | Point::PlaceholderRemove
                | Point::PlaceholderRemoveSync
                | Point::Published
                | Point::ProbeLink
                | Point::ProbeLinkSync
                | Point::ProbeRemove
                | Point::ProbeRemoveSync
                | Point::Detach
                | Point::DetachSync
                | Point::LinkDest
                | Point::LinkDestSync
                | Point::PrivateRemove
                | Point::PrivateRemoveSync
                | Point::CaseFirstLeg
                | Point::CaseFirstSync
                | Point::CaseSecondLeg
                | Point::CaseSecondSync
                | Point::SpareRemove
                | Point::SpareRemoveSync
                | Point::RestoreSource
                | Point::RestoreSourceSync
        )
    };
    let steps = reached.iter().filter(|(point, _)| step(point));
    steps.cloned().collect()
}

/// The steps of `steps` that follow the first reach of `point`.
fn steps_after(steps: &[(Point, String)], point: Point) -> Vec<(Point, String)> {
    let after = steps.iter().skip_while(|(reached, _)| *reached != point);
    after.skip(1).cloned().collect()
}

/// One step of a leg, as [`leg_steps`] answers it.
fn step(point: Point, item: &str) -> (Point, String) {
    (point, item.to_string())
}

/// Publish `sealed` in the fixture's workspace: the answer, and the steps
/// of its leg the publication reached.
fn publish(
    f: &Fixture,
    sealed: SealedMove,
) -> (
    std::result::Result<PublishedMove, MoveFault>,
    Vec<(Point, String)>,
) {
    let log = move_hooks::log(&[f.root()]);
    let published = f.workspace.publish_move(sealed);
    let reached = leg_steps(&log.entries());
    drop(log);
    (published, reached)
}

/// [`publish`] on a filesystem with no rename that refuses an existing
/// name.
#[cfg(unix)]
fn publish_by_links(
    f: &Fixture,
    sealed: SealedMove,
) -> (
    std::result::Result<PublishedMove, MoveFault>,
    Vec<(Point, String)>,
) {
    let _native_off = crate::no_replace::native_off::scope();
    publish(f, sealed)
}

/// Whether a publication answered `Ok` with the leg `leg`.
fn moved_by(published: &std::result::Result<PublishedMove, MoveFault>, leg: MoveLeg) -> bool {
    matches!(published, Ok(moved) if moved.leg() == leg)
}

/// The fixture's file sealed for its move to `to`, with the private names
/// its plan reserved.
#[track_caller]
fn sealed_file(f: &Fixture, to: &str) -> (Vec<String>, SealedMove) {
    let (reserved, sealed) = seal_to(f, to);
    let sealed = sealed
        .unwrap_or_else(|fault| panic!("the move of {FILE} to {to} was not sealed: {fault:?}"));
    (reserved, sealed)
}

/// The new spelling of the fixture's file in a change of its name's case.
const CASED: &str = "notes/A.md";

/// The fixture's file sealed for a change of its name's case to
/// [`CASED`], fed as one where the volume holds the two spellings apart.
#[track_caller]
fn sealed_case(f: &Fixture) -> (Vec<String>, SealedMove) {
    let _fed = move_hooks::feed_case_only(f.root(), FILE);
    sealed_file(f, CASED)
}

/// The fixture's folder `notes` sealed for its move to `to`, with the
/// private names its plan reserved.
#[track_caller]
fn sealed_folder_to(f: &Fixture, to: &str) -> (Vec<String>, SealedMove) {
    let plan = stable(f, "notes", to);
    let reserved = plan.reserved();
    let manifest = MoveManifest {
        sources: carrying(FILE, &format!("{to}/a.md"), None).sources,
        ..MoveManifest::default()
    };
    let evidence = plan
        .read_sources(&f.workspace, manifest)
        .unwrap_or_else(|error| panic!("reading the sources of notes: {error}"));
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("notes was not sealed: {fault:?}"));
    (reserved, sealed)
}

/// The fixture's folder `notes` sealed for a change of its name's case to
/// `Notes`, fed as one where the volume holds the two spellings apart.
#[track_caller]
fn sealed_case_folder(f: &Fixture) -> (Vec<String>, SealedMove) {
    let _fed = move_hooks::feed_case_only(f.root(), "notes");
    sealed_folder_to(f, "Notes")
}

/// Whether the fixture's volume holds two spellings of one name equal.
fn folds(f: &Fixture) -> bool {
    f.disk().join("NOTES").exists()
}

#[cfg(target_os = "linux")]
#[test]
fn a_case_sensitive_move_can_change_a_file_or_folder_spelling() {
    for (from, to) in [("notes/note.md", "notes/NOTE.md"), ("dir", "Dir")] {
        let f = fixture();
        if from == "dir" {
            std::fs::create_dir(f.disk().join(from)).unwrap();
        } else {
            std::fs::write(f.disk().join(from), TEXT).unwrap();
        }
        let number = number_at_path(&f.disk().join(from));
        assert!(!f.disk().join(to).try_exists().unwrap());
        let plan = stable(&f, from, to);
        let evidence = plan
            .read_sources(&f.workspace, MoveManifest::default())
            .unwrap();
        let sealed = plan.seal(&f.workspace, evidence).unwrap();
        f.workspace.publish_move(sealed).unwrap();
        assert_eq!(number_at_path(&f.disk().join(to)), number);
        assert!(!f.disk().join(from).try_exists().unwrap());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_case_sensitive_move_ignores_a_destination_sibling_in_another_case() {
    let f = fixture();
    let sibling = f.disk().join("notes/B.md");
    std::fs::write(&sibling, b"other").unwrap();
    let number = number_at_path(&f.disk().join(FILE));
    drop(published_bare(&f, BESIDE));
    assert_eq!(number_at_path(&f.disk().join(BESIDE)), number);
    assert_eq!(std::fs::read(sibling).unwrap(), b"other");
}

#[cfg(target_os = "linux")]
#[test]
fn a_case_sensitive_move_resumes_beside_a_source_sibling_in_another_case() {
    let f = fixture();
    let (from, to) = ("notes/readme.md", "notes/other.md");
    std::fs::write(f.disk().join(from), TEXT).unwrap();
    std::fs::write(f.disk().join("notes/Readme.md"), b"other").unwrap();
    let plan = stable(&f, from, to);
    let evidence = plan
        .read_sources(&f.workspace, carrying(from, to, None))
        .unwrap();
    let sealed = plan.seal(&f.workspace, evidence).unwrap();
    let id = sealed.intent_id().to_owned();
    drop(f.workspace.publish_move(sealed).unwrap());
    let (f, ()) = f.reopen(|_| ());
    let replay = f.workspace.replay_moves().unwrap();
    assert_eq!((replay.resumed.len(), replay.held.len()), (1, 0));
    assert_eq!(replay.resumed[0].intent().intent_id(), id);
    assert_eq!(
        std::fs::read(f.disk().join("notes/Readme.md")).unwrap(),
        b"other"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_case_sensitive_move_observes_a_deleted_target_beside_another_spelling() {
    let f = fixture();
    drop(published_bare(&f, BESIDE));
    std::fs::write(f.disk().join("notes/B.md"), b"other").unwrap();
    std::fs::remove_file(f.disk().join(BESIDE)).unwrap();
    assert_saw(&f.observe(BESIDE), Saw::Unproved(Unproved::Absent), BESIDE);
    let _fail = move_hooks::fail_at(f.root(), BESIDE, Point::NumberRead, 1);
    assert_saw(
        &f.observe(BESIDE),
        Saw::Unobserved(Unobserved::Fault),
        BESIDE,
    );
}

/// The whole number of the entry at `path`, `None` where nothing is there.
fn number_or_none(path: &Path) -> Option<FileNumber> {
    let held = FileNumber::at_path(path).ok().flatten();
    held.map(|(number, _)| number)
}

/// The bytes of the file at `path` and its whole number, `None` for what
/// is not there.
#[cfg(unix)]
fn file_or_none(path: &Path) -> (Option<Vec<u8>>, Option<FileNumber>) {
    (std::fs::read(path).ok(), number_or_none(path))
}

/// At the `nth` reach of `point` under `root`, run `step` and answer what
/// it answers: another program's step, or a failure of the call the point
/// names.
#[cfg(unix)]
fn acting_at(
    root: &Path,
    point: Point,
    nth: usize,
    step: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
) -> move_hooks::Observing {
    let root = root.to_path_buf();
    let reaches = AtomicUsize::new(0);
    move_hooks::observe(move |reached| {
        if reached.scope == root
            && reached.point == point
            && reaches.fetch_add(1, Ordering::SeqCst) + 1 == nth
        {
            return step();
        }
        Ok(())
    })
}

/// Put a new file holding `theirs` at `path` by a rename onto it, as
/// another program's save does, and answer its whole number.
#[cfg(unix)]
fn put_theirs(path: &Path, staged: &Path) -> FileNumber {
    std::fs::write(staged, b"theirs").unwrap();
    let number = number_at_path(staged);
    std::fs::rename(staged, path).unwrap();
    number
}

/// The open record of the move `id` as its file spells it, asserted to be
/// at its name and to parse.
#[cfg(unix)]
#[track_caller]
fn record_of(f: &Fixture, id: &str) -> serde_json::Value {
    let path = store_root(f).join(format!("moves/{id}.json"));
    let parsed = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    assert!(
        parsed.is_some(),
        "the record {} is at its name and parses",
        path.display()
    );
    parsed.unwrap_or_default()
}

#[test]
fn a_file_moves_by_the_native_rename_and_its_placeholder_goes() {
    // The file moves by one rename, and its placeholder goes.
    let f = fixture();
    let number = number_at_path(&f.disk().join(FILE));
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let record = format!("moves/{}.json", sealed.intent_id());
    let (published, steps) = publish(&f, sealed);
    assert!(
        moved_by(&published, MoveLeg::Native),
        "the move: {}",
        answered(&published)
    );
    assert_eq!(
        names_in(&f.disk().join("notes")),
        vec!["b.md".to_string()],
        "the destination alone is left in the folder: no source, no placeholder"
    );
    assert_eq!(
        number_or_none(&f.disk().join(BESIDE)),
        Some(number),
        "the destination holds the source's number"
    );
    assert_eq!(
        records(&f),
        vec![record],
        "the record is still the open one"
    );
    let mut expected = Vec::new();
    if cfg!(unix) {
        let private = reserved.first().cloned().unwrap_or_default();
        expected.extend([
            step(Point::NativeRename, FILE),
            step(Point::LegTaken(MoveLeg::Native), FILE),
            step(Point::NativeSourceSync, "notes"),
            step(Point::NativeDestSync, "notes"),
            step(Point::PlaceholderRemove, &private),
            step(Point::PlaceholderRemoveSync, "notes"),
        ]);
    } else {
        expected.extend([
            step(Point::LegTaken(MoveLeg::Native), FILE),
            step(Point::NativeRename, FILE),
            step(Point::NativeSourceSync, "notes"),
            step(Point::NativeDestSync, "notes"),
        ]);
    }
    expected.push(step(Point::Published, FILE));
    assert_eq!(
        steps, expected,
        "both folders are synced before the move is published"
    );

    // The record at its name is not the bytes this value wrote: nothing
    // moves.
    let f = fixture();
    let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
    let number = number_at_path(&source);
    let (_, sealed) = sealed_file(&f, BESIDE);
    let path = store_root(&f).join(format!("moves/{}.json", sealed.intent_id()));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.push(b'\n');
    std::fs::write(&path, &bytes).unwrap();
    let (published, steps) = publish(&f, sealed);
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a record that is not this value's: {}",
        answered(&published)
    );
    assert_eq!(steps, Vec::new(), "no step of a leg is reached");
    assert_eq!(
        (number_or_none(&source), number_or_none(&destination)),
        (Some(number), None),
        "nothing moved"
    );

    #[cfg(unix)]
    {
        // Another program's file takes the placeholder's name before its
        // removal: the move landed, and that file is kept.
        let f = fixture();
        let (reserved, sealed) = sealed_file(&f, BESIDE);
        let private = f.disk().join(&reserved[0]);
        let theirs = f.disk().join("theirs.md");
        std::fs::write(&theirs, b"theirs").unwrap();
        let planted = number_at_path(&theirs);
        let replacing = at_reach(f.root(), Point::PlaceholderRemove, 1, {
            let private = private.clone();
            move || std::fs::rename(&theirs, &private).unwrap()
        });
        let (published, _) = publish(&f, sealed);
        drop(replacing);
        assert!(
            matches!(published, Err(MoveFault::Uncertain { .. })),
            "a file that took the placeholder's name: {}",
            answered(&published)
        );
        assert_eq!(
            file_or_none(&private),
            (Some(b"theirs".to_vec()), Some(planted)),
            "the file at the private name keeps its bytes and its number"
        );

        // A record that witnesses no placeholder: the seal's placeholder
        // was removed and the seal could not end. Nothing moves.
        let f = fixture();
        let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
        let number = number_at_path(&source);
        let unsynced = move_hooks::fail_at(f.root(), "", Point::PlaceholderDirSync, 1);
        let unended = move_hooks::fail_at(f.root(), "", Point::PlaceholderRemoveSync, 1);
        let (reserved, sealed) = seal_beside(&f);
        drop((unsynced, unended));
        assert!(
            matches!(sealed, Err(MoveFault::Uncertain { .. })),
            "a seal that could not end: {}",
            answered(&sealed)
        );
        let Err(MoveFault::Uncertain { sealed, .. }) = sealed else {
            return;
        };
        assert!(
            open_record(&f, sealed.intent_id())["placeholder"].is_null()
                && !f.disk().join(&reserved[0]).exists(),
            "the record witnesses no placeholder, and none is at its name"
        );
        let (published, steps) = publish(&f, *sealed);
        assert!(
            matches!(published, Err(MoveFault::Uncertain { .. })),
            "a record with no witness: {}",
            answered(&published)
        );
        assert_eq!(steps, Vec::new(), "no step of a leg is reached");
        assert_eq!(
            (number_or_none(&source), number_or_none(&destination)),
            (Some(number), None),
            "nothing moved"
        );

        // Another program's file is at the private name before the leg: it
        // is kept, and nothing moves.
        let f = fixture();
        let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
        let number = number_at_path(&source);
        let (reserved, sealed) = sealed_file(&f, BESIDE);
        let private = f.disk().join(&reserved[0]);
        let planted = put_theirs(&private, &f.disk().join("theirs.md"));
        let (published, steps) = publish(&f, sealed);
        assert!(
            matches!(published, Err(MoveFault::Uncertain { .. })),
            "another file at the private name: {}",
            answered(&published)
        );
        assert_eq!(steps, Vec::new(), "no step of a leg is reached");
        assert_eq!(
            (number_or_none(&source), number_or_none(&destination)),
            (Some(number), None),
            "nothing moved"
        );
        assert_eq!(
            file_or_none(&private),
            (Some(b"theirs".to_vec()), Some(planted)),
            "the file at the private name is kept"
        );

        // Another program's file is at the source's name before the leg:
        // it is kept there, and the move is not published.
        let f = fixture();
        let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
        let (_, sealed) = sealed_file(&f, BESIDE);
        let planted = put_theirs(&source, &f.disk().join("theirs.md"));
        let (published, steps) = publish(&f, sealed);
        assert!(
            matches!(
                published,
                Err(MoveFault::Unpublished {
                    error: ChanError::WriteConflict { .. },
                    ..
                })
            ),
            "another file at the source's name: {}",
            answered(&published)
        );
        assert_eq!(steps, Vec::new(), "no step of a leg is reached");
        assert_eq!(
            (file_or_none(&source), number_or_none(&destination)),
            ((Some(b"theirs".to_vec()), Some(planted)), None),
            "the other file is kept at the source's name, and nothing moved"
        );

        // The destination's folder is renamed aside and another folder made
        // at its path before the leg: nothing moves.
        let f = fixture_with_archive(fixture());
        let source = f.disk().join(FILE);
        let number = number_at_path(&source);
        let (_, sealed) = sealed_file(&f, "archive/a.md");
        std::fs::rename(f.disk().join("archive"), f.disk().join("aside")).unwrap();
        std::fs::create_dir(f.disk().join("archive")).unwrap();
        let (published, steps) = publish(&f, sealed);
        assert!(
            matches!(published, Err(MoveFault::Uncertain { .. })),
            "a destination folder replaced before the leg: {}",
            answered(&published)
        );
        assert_eq!(steps, Vec::new(), "no step of a leg is reached");
        assert_eq!(
            (
                number_or_none(&source),
                names_in(&f.disk().join("archive")),
                names_in(&f.disk().join("aside"))
            ),
            (Some(number), Vec::<String>::new(), Vec::<String>::new()),
            "the entry is at its source, and neither folder holds anything"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_file_without_the_native_rename_moves_by_probe_detach_and_link() {
    let f = fixture();
    let number = number_at_path(&f.disk().join(FILE));
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let (private, probe) = (reserved[0].clone(), reserved[1].clone());
    let (published, steps) = publish_by_links(&f, sealed);
    assert!(
        moved_by(&published, MoveLeg::Link),
        "the move: {}",
        answered(&published)
    );
    assert_eq!(
        steps,
        vec![
            step(Point::NativeRename, FILE),
            step(Point::LegTaken(MoveLeg::Link), FILE),
            step(Point::ProbeLink, &probe),
            step(Point::ProbeLinkSync, "notes"),
            step(Point::ProbeRemove, &probe),
            step(Point::ProbeRemoveSync, "notes"),
            step(Point::Detach, FILE),
            step(Point::DetachSync, "notes"),
            step(Point::LinkDest, BESIDE),
            step(Point::LinkDestSync, "notes"),
            step(Point::PrivateRemove, &private),
            step(Point::PrivateRemoveSync, "notes"),
            step(Point::Published, FILE),
        ],
        "the native call answers that there is none, then the steps of the link leg, each with its sync"
    );
    assert_eq!(
        names_in(&f.disk().join("notes")),
        vec!["b.md".to_string()],
        "no source, no private name, no probe name"
    );
    assert_eq!(
        number_or_none(&f.disk().join(BESIDE)),
        Some(number),
        "the destination holds the source's number"
    );

    // Another program's file takes the probe name after the probe was
    // proved, before it is unlinked: it is kept.
    let f = fixture();
    let source = f.disk().join(FILE);
    let number = number_at_path(&source);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let record = format!("moves/{}.json", sealed.intent_id());
    let probe = f.disk().join(&reserved[1]);
    let theirs = f.disk().join("theirs.md");
    std::fs::write(&theirs, b"theirs").unwrap();
    let planted = number_at_path(&theirs);
    let replacing = at_reach(f.root(), Point::ProbeRemove, 1, {
        let probe = probe.clone();
        move || std::fs::rename(&theirs, &probe).unwrap()
    });
    let (published, _) = publish_by_links(&f, sealed);
    drop(replacing);
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a file that took the probe name: {}",
        answered(&published)
    );
    assert_eq!(
        file_or_none(&probe),
        (Some(b"theirs".to_vec()), Some(planted)),
        "the file at the probe name keeps its bytes and its number"
    );
    assert_eq!(
        (number_or_none(&source), records(&f)),
        (Some(number), vec![record]),
        "the source holds its entry, and the record is at its name"
    );

    // The probe's folder cannot be synced: the probe's link is unlinked,
    // and the move is not published.
    let f = fixture();
    let source = f.disk().join(FILE);
    let number = number_at_path(&source);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let probe = f.disk().join(&reserved[1]);
    let failed = move_hooks::fail_at(f.root(), "", Point::ProbeLinkSync, 1);
    let (published, steps) = publish_by_links(&f, sealed);
    drop(failed);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::Io(_),
                ..
            })
        ),
        "a probe whose folder was not synced: {}",
        answered(&published)
    );
    assert_eq!(
        (number_or_none(&probe), number_or_none(&source)),
        (None, Some(number)),
        "the probe name holds nothing, and the source its entry"
    );
    assert_eq!(
        steps_after(&steps, Point::ProbeLinkSync),
        vec![
            step(Point::ProbeRemove, &reserved[1]),
            step(Point::ProbeRemoveSync, "notes"),
        ],
        "the probe's link is unlinked, and its folder synced"
    );

    // The same, and the sync after the probe's link was unlinked fails as
    // well: the move is uncertain.
    let f = fixture();
    let source = f.disk().join(FILE);
    let number = number_at_path(&source);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let probe = f.disk().join(&reserved[1]);
    let unlinked = move_hooks::fail_at(f.root(), "", Point::ProbeLinkSync, 1);
    let unsynced = move_hooks::fail_at(f.root(), "", Point::ProbeRemoveSync, 1);
    let (published, _) = publish_by_links(&f, sealed);
    drop((unlinked, unsynced));
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a probe's removal whose folder was not synced: {}",
        answered(&published)
    );
    assert_eq!(
        (number_or_none(&probe), number_or_none(&source)),
        (None, Some(number)),
        "the probe name holds nothing, and the source its entry"
    );

    // Another program's file takes the private name while the probe's
    // removal is synced: it is kept, and the source is never renamed.
    let f = fixture();
    let source = f.disk().join(FILE);
    let before = file_or_none(&source);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let private = f.disk().join(&reserved[0]);
    let theirs = f.disk().join("theirs.md");
    std::fs::write(&theirs, b"theirs").unwrap();
    let planted = number_at_path(&theirs);
    let taking = at_reach(f.root(), Point::ProbeRemoveSync, 1, {
        let private = private.clone();
        move || std::fs::rename(&theirs, &private).unwrap()
    });
    let (published, steps) = publish_by_links(&f, sealed);
    drop(taking);
    assert!(
        matches!(
            &published,
            Err(MoveFault::Uncertain {
                error: ChanError::Io(message),
                ..
            }) if message.contains(&reserved[0])
        ),
        "a private name taken before the rename onto it: {}",
        answered(&published)
    );
    assert_eq!(
        (file_or_none(&private), file_or_none(&source)),
        ((Some(b"theirs".to_vec()), Some(planted)), before),
        "the file at the private name keeps its bytes and its number, and the source is unchanged"
    );
    assert!(
        !steps.iter().any(|(point, _)| *point == Point::Detach),
        "no rename onto the private name is reached: {steps:?}"
    );

    // Another program replaces the source before its probe link: the link
    // made of its file is unlinked again, and its file is at the source.
    let f = fixture();
    let source = f.disk().join(FILE);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let probe = f.disk().join(&reserved[1]);
    let theirs = f.disk().join("theirs.md");
    std::fs::write(&theirs, b"theirs").unwrap();
    let planted = number_at_path(&theirs);
    let swapping = at_reach(f.root(), Point::ProbeLink, 1, {
        let (source, aside) = (source.clone(), f.disk().join("aside.md"));
        move || {
            std::fs::rename(&source, &aside).unwrap();
            std::fs::rename(&theirs, &source).unwrap();
        }
    });
    let (published, _) = publish_by_links(&f, sealed);
    drop(swapping);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::WriteConflict { .. },
                ..
            })
        ),
        "a source replaced before its probe link: {}",
        answered(&published)
    );
    assert_eq!(
        (file_or_none(&source), number_or_none(&probe)),
        ((Some(b"theirs".to_vec()), Some(planted)), None),
        "the other file is at the source's name, and the probe name holds nothing"
    );

    // The same with a symbolic link put at the source's name: the probe
    // name's link of it is unlinked again by its number and its kind.
    let f = fixture();
    let source = f.disk().join(FILE);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let probe = f.disk().join(&reserved[1]);
    let link = f.disk().join("link.md");
    std::os::unix::fs::symlink("nowhere.md", &link).unwrap();
    let linked = number_at_path(&link);
    let swapping = at_reach(f.root(), Point::ProbeLink, 1, {
        let (source, aside) = (source.clone(), f.disk().join("aside.md"));
        move || {
            std::fs::rename(&source, &aside).unwrap();
            std::fs::rename(&link, &source).unwrap();
        }
    });
    let (published, steps) = publish_by_links(&f, sealed);
    drop(swapping);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::WriteConflict { .. },
                ..
            })
        ),
        "a symbolic link put at the source before its probe link: {}",
        answered(&published)
    );
    assert_eq!(
        (
            std::fs::read_link(&source).ok(),
            number_or_none(&source),
            number_or_none(&probe)
        ),
        (
            Some(std::path::PathBuf::from("nowhere.md")),
            Some(linked),
            None
        ),
        "the link is at the source's name with its number, and the probe name holds nothing"
    );
    assert_eq!(
        steps_after(&steps, Point::ProbeLink),
        vec![
            step(Point::ProbeLinkSync, "notes"),
            step(Point::ProbeRemove, &reserved[1]),
            step(Point::ProbeRemoveSync, "notes"),
        ],
        "the link was made at the probe name, then unlinked and its folder synced"
    );
}

#[cfg(unix)]
#[test]
fn a_destination_taken_after_the_detach_puts_the_source_back() {
    let f = fixture();
    let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
    let before = file_or_none(&source);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let private = reserved[0].clone();
    let taking = at_reach(f.root(), Point::LinkDest, 1, {
        let destination = destination.clone();
        move || std::fs::write(&destination, b"theirs").unwrap()
    });
    let (published, steps) = publish_by_links(&f, sealed);
    drop(taking);
    assert!(
        matches!(
            &published,
            Err(MoveFault::Unpublished {
                error: ChanError::PathAlreadyExists(path),
                ..
            }) if path == BESIDE
        ),
        "a destination taken after the detach: {}",
        answered(&published)
    );
    assert_eq!(
        std::fs::read(&destination).ok(),
        Some(b"theirs".to_vec()),
        "the file that took the destination is kept"
    );
    assert_eq!(
        file_or_none(&source),
        before,
        "the source is back at its name with its bytes and its number"
    );
    assert_eq!(
        number_or_none(&f.disk().join(&private)),
        None,
        "the private name holds nothing"
    );
    assert_eq!(
        steps_after(&steps, Point::LinkDest),
        vec![
            step(Point::RestoreSource, FILE),
            step(Point::RestoreSourceSync, "notes"),
            step(Point::PrivateRemove, &private),
            step(Point::PrivateRemoveSync, "notes"),
        ],
        "the put-back's steps, each with its sync"
    );

    // The put-back's sync of the source's folder fails: the entry is at
    // its source's name again, its second link at the private name is kept,
    // and the move is uncertain.
    let f = fixture();
    let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
    let number = number_at_path(&source);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let record = format!("moves/{}.json", sealed.intent_id());
    let taking = at_reach(f.root(), Point::LinkDest, 1, {
        let destination = destination.clone();
        move || std::fs::write(&destination, b"theirs").unwrap()
    });
    let failed = move_hooks::fail_at(f.root(), "", Point::RestoreSourceSync, 1);
    let (published, _) = publish_by_links(&f, sealed);
    drop((taking, failed));
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a put-back whose folder was not synced: {}",
        answered(&published)
    );
    assert_eq!(
        (
            number_or_none(&source),
            number_or_none(&f.disk().join(&reserved[0])),
            records(&f)
        ),
        (Some(number), Some(number), vec![record]),
        "the entry at its source and at the private name, and the record at its name"
    );
}

#[cfg(unix)]
#[test]
fn a_link_the_filesystem_refuses_leaves_the_source_untouched() {
    use crate::no_replace::hooks::{force, Arm};
    let f = fixture();
    let source = f.disk().join(FILE);
    let before = file_or_none(&source);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let (private, probe) = (f.disk().join(&reserved[0]), f.disk().join(&reserved[1]));
    let placeholder = number_or_none(&private);
    let forced = force(Arm::Copy);
    let (published, steps) = publish(&f, sealed);
    drop(forced);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::NoReplaceUnsupported { .. },
                ..
            })
        ),
        "a filesystem that links nothing: {}",
        answered(&published)
    );
    assert_eq!(file_or_none(&source), before, "the source is untouched");
    assert_eq!(
        (number_or_none(&probe), number_or_none(&private)),
        (None, placeholder),
        "no probe link, and the placeholder at the private name"
    );
    assert_eq!(
        steps,
        vec![
            step(Point::NativeRename, FILE),
            step(Point::LegTaken(MoveLeg::Link), FILE),
            step(Point::ProbeLink, &reserved[1]),
        ],
        "the rename answers that there is no such call, and nothing after the probe's link is reached"
    );
}

#[test]
fn a_folder_moves_whole_and_both_parents_are_synced() {
    let f = fixture_with_archive(fixture());
    let (folder, file) = (
        number_at_path(&f.disk().join("notes")),
        number_at_path(&f.disk().join(FILE)),
    );
    let plan = stable(&f, "notes", "archive/notes");
    let manifest = || MoveManifest {
        sources: carrying(FILE, "archive/notes/a.md", None).sources,
        ..MoveManifest::default()
    };
    let evidence = plan.read_sources(&f.workspace, manifest()).unwrap();
    // Another reading of the same plan, alive while the folder moves: it
    // holds nothing of the folder or under it.
    let kept = plan.read_sources(&f.workspace, manifest()).unwrap();
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("notes was not sealed: {fault:?}"));
    let (published, steps) = publish(&f, sealed);
    drop(kept);
    assert!(
        moved_by(&published, MoveLeg::Native),
        "the folder's move: {}",
        answered(&published)
    );
    assert_eq!(
        (
            number_or_none(&f.disk().join("archive/notes")),
            number_or_none(&f.disk().join("archive/notes/a.md")),
            number_or_none(&f.disk().join("notes")),
        ),
        (Some(folder), Some(file), None),
        "the folder moved whole"
    );
    assert_eq!(
        steps,
        vec![
            step(Point::LegTaken(MoveLeg::Native), "notes"),
            step(Point::NativeRename, "notes"),
            step(Point::NativeSourceSync, ""),
            step(Point::NativeDestSync, "archive"),
            step(Point::Published, "notes"),
        ],
        "both parents are synced before the move is published"
    );
}

#[cfg(unix)]
#[test]
fn a_file_swapped_in_for_a_sealed_folder_is_never_detached() {
    let f = fixture_with_archive(fixture());
    let (_, sealed) = sealed_folder_to(&f, "archive/notes");
    let folder = f.disk().join("notes");
    let swapping = at_reach(f.root(), Point::NativeRename, 1, {
        let (folder, aside) = (folder.clone(), f.disk().join("aside"));
        move || {
            std::fs::rename(&folder, &aside).unwrap();
            std::fs::write(&folder, b"theirs").unwrap();
        }
    });
    let (published, _) = publish_by_links(&f, sealed);
    drop(swapping);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::WriteConflict { .. },
                ..
            })
        ),
        "a file put at the sealed folder's name: {}",
        answered(&published)
    );
    assert_eq!(
        std::fs::read(&folder).ok(),
        Some(b"theirs".to_vec()),
        "the file is at the folder's name with its bytes"
    );
    assert_eq!(
        names_in(&f.disk().join("archive")),
        Vec::<String>::new(),
        "nothing is at the destination"
    );
    let mut names = names_in(f.disk());
    names.extend(names_in(&f.disk().join("archive")));
    names.retain(|name| fs_ops::is_made_temp_name(name));
    assert_eq!(
        names,
        Vec::<String>::new(),
        "no private name was made in either parent"
    );

    // With the platform's rename the swapped-in file is moved whole: what
    // arrived at the destination is not the sealed folder.
    let f = fixture_with_archive(fixture());
    let (_, sealed) = sealed_folder_to(&f, "archive/notes");
    let record = format!("moves/{}.json", sealed.intent_id());
    let (folder, destination) = (f.disk().join("notes"), f.disk().join("archive/notes"));
    let theirs = f.disk().join("theirs.md");
    std::fs::write(&theirs, b"theirs").unwrap();
    let planted = number_at_path(&theirs);
    let swapping = at_reach(f.root(), Point::NativeRename, 1, {
        let (folder, aside) = (folder.clone(), f.disk().join("aside"));
        move || {
            std::fs::rename(&folder, &aside).unwrap();
            std::fs::rename(&theirs, &folder).unwrap();
        }
    });
    let (published, _) = publish(&f, sealed);
    drop(swapping);
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a file moved in place of the sealed folder: {}",
        answered(&published)
    );
    assert_eq!(
        (file_or_none(&destination), records(&f)),
        ((Some(b"theirs".to_vec()), Some(planted)), vec![record]),
        "the other program's file is at the destination with its number, and the record at its name"
    );
}

/// The fixture's file, fed as a change of its name's case, moves through
/// its private name to [`CASED`], and on Unix its spare goes.
#[track_caller]
fn assert_case_only_file_moves(f: &Fixture) {
    let number = number_at_path(&f.disk().join(FILE));
    let (reserved, sealed) = sealed_case(f);
    let private = reserved[0].clone();
    let (published, steps) = publish(f, sealed);
    assert!(
        moved_by(&published, MoveLeg::CaseOnly),
        "the change of case: {}",
        answered(&published)
    );
    assert_eq!(
        names_in(&f.disk().join("notes")),
        vec!["A.md".to_string()],
        "the folder lists the new spelling alone: no private name, no spare"
    );
    assert_eq!(
        (
            number_or_none(&f.disk().join(CASED)),
            number_or_none(&f.disk().join(&private))
        ),
        (Some(number), None),
        "the new spelling holds the entry's number"
    );
    let mut expected = vec![
        step(Point::CaseFirstLeg, FILE),
        step(Point::LegTaken(MoveLeg::CaseOnly), FILE),
        step(Point::CaseFirstSync, "notes"),
        step(Point::CaseSecondLeg, CASED),
        step(Point::CaseSecondSync, "notes"),
    ];
    // A file's plan reserves a spare on Unix alone: off Unix nothing is
    // removed after the second rename.
    #[cfg(unix)]
    expected.extend([
        step(Point::SpareRemove, &reserved[2]),
        step(Point::SpareRemoveSync, "notes"),
    ]);
    expected.push(step(Point::Published, FILE));
    assert_eq!(
        steps, expected,
        "the two renames, each with its folder's sync, then the spare on Unix"
    );
}

#[test]
fn a_case_only_file_moves_through_its_private_name() {
    assert_case_only_file_moves(&fixture());

    // The faults below use helpers compiled on Unix alone.
    #[cfg(unix)]
    {
        // An entry is made at the new spelling before the second rename,
        // where the two spellings are two names of this volume: the entry
        // is put back at its source spelling.
        let f = fixture();
        if !folds(&f) {
            let source = f.disk().join(FILE);
            let before = file_or_none(&source);
            let (reserved, sealed) = sealed_case(&f);
            let cased = f.disk().join(CASED);
            let planting = at_reach(f.root(), Point::CaseSecondLeg, 1, {
                let cased = cased.clone();
                move || std::fs::write(&cased, b"theirs").unwrap()
            });
            let (published, steps) = publish(&f, sealed);
            drop(planting);
            assert!(
                matches!(
                    &published,
                    Err(MoveFault::Unpublished {
                        error: ChanError::PathAlreadyExists(path),
                        ..
                    }) if path == CASED
                ),
                "a new spelling taken before the second rename: {}",
                answered(&published)
            );
            assert_eq!(
                std::fs::read(&cased).ok(),
                Some(b"theirs".to_vec()),
                "the entry at the new spelling is kept"
            );
            assert_eq!(
                (
                    file_or_none(&source),
                    number_or_none(&f.disk().join(&reserved[0]))
                ),
                (before, None),
                "the entry is back at its source spelling, and the private name holds nothing"
            );
            assert_eq!(
                steps_after(&steps, Point::CaseSecondLeg),
                vec![
                    step(Point::RestoreSource, FILE),
                    step(Point::RestoreSourceSync, "notes"),
                ],
                "the put-back's rename, then its sync"
            );
        }

        // Another program's file is put at the private name before the
        // first rename, which answers an error: that file is kept, nothing
        // is put back, and the move is uncertain.
        let f = fixture();
        let source = f.disk().join(FILE);
        let before = file_or_none(&source);
        let (reserved, sealed) = sealed_case(&f);
        let record = format!("moves/{}.json", sealed.intent_id());
        let private = f.disk().join(&reserved[0]);
        let theirs = f.disk().join("theirs.md");
        std::fs::write(&theirs, b"theirs").unwrap();
        let planted = number_at_path(&theirs);
        let planting = acting_at(f.root(), Point::CaseFirstLeg, 1, {
            let private = private.clone();
            move || {
                std::fs::rename(&theirs, &private)?;
                Err(std::io::Error::other("a test fails the first rename"))
            }
        });
        let (published, steps) = publish(&f, sealed);
        drop(planting);
        assert!(
            matches!(published, Err(MoveFault::Uncertain { .. })),
            "a private name taken before the first rename: {}",
            answered(&published)
        );
        assert_eq!(
            (file_or_none(&private), file_or_none(&source), records(&f)),
            (
                (Some(b"theirs".to_vec()), Some(planted)),
                before,
                vec![record]
            ),
            "the file at the private name is kept, the source is untouched, the record at its name"
        );
        assert_eq!(
            steps_after(&steps, Point::CaseFirstLeg),
            vec![step(Point::LegTaken(MoveLeg::CaseOnly), FILE)],
            "nothing is put back"
        );

        // Another program gives the entry its source spelling again while
        // the first rename's folder is synced, which fails: nothing was put
        // back by this call, so nothing of it is durable, and the move is
        // uncertain.
        let f = fixture();
        let (reserved, sealed) = sealed_case(&f);
        let restoring = acting_at(f.root(), Point::CaseFirstSync, 1, {
            let (private, source) = (f.disk().join(&reserved[0]), f.disk().join(FILE));
            move || {
                std::fs::rename(&private, &source)?;
                Err(std::io::Error::other(
                    "a test fails the first rename's sync",
                ))
            }
        });
        let (published, _) = publish(&f, sealed);
        drop(restoring);
        assert!(
            matches!(published, Err(MoveFault::Uncertain { .. })),
            "a private name emptied by another program: {}",
            answered(&published)
        );
    }

    // A volume that holds the two spellings equal.
    let test = "a_case_only_file_moves_through_its_private_name";
    if let Some(base) = crate::workspace::casefold_test_dir(test) {
        assert_case_only_file_moves(&fixture_under(&base));
    }
}

/// The fixture's folder, fed as a change of its name's case, moves
/// through its private name to `Notes`.
#[track_caller]
fn assert_case_only_folder_moves(f: &Fixture) {
    let (folder, file) = (
        number_at_path(&f.disk().join("notes")),
        number_at_path(&f.disk().join(FILE)),
    );
    let (reserved, sealed) = sealed_case_folder(f);
    let (published, steps) = publish(f, sealed);
    assert!(
        moved_by(&published, MoveLeg::CaseOnly),
        "the change of case: {}",
        answered(&published)
    );
    let names = names_in(f.disk());
    assert!(
        names.contains(&"Notes".to_string()) && !names.contains(&"notes".to_string()),
        "the root lists the new spelling alone: {names:?}"
    );
    assert_eq!(
        (
            number_or_none(&f.disk().join("Notes")),
            number_or_none(&f.disk().join("Notes/a.md")),
            number_or_none(&f.disk().join(&reserved[0])),
        ),
        (Some(folder), Some(file), None),
        "the folder moved whole, and the private name holds nothing"
    );
    assert_eq!(
        steps,
        vec![
            step(Point::CaseFirstLeg, "notes"),
            step(Point::LegTaken(MoveLeg::CaseOnly), "notes"),
            step(Point::CaseFirstSync, ""),
            step(Point::CaseSecondLeg, "Notes"),
            step(Point::CaseSecondSync, ""),
            step(Point::Published, "notes"),
        ],
        "the two renames, each with its folder's sync"
    );
}

#[test]
fn a_case_only_folder_moves_through_its_private_name() {
    assert_case_only_folder_moves(&fixture());

    // An entry is made at the new spelling before the second rename, where
    // the two spellings are two names of this volume: the folder is put
    // back at its source spelling.
    let f = fixture();
    if !folds(&f) {
        let folder = number_at_path(&f.disk().join("notes"));
        let (reserved, sealed) = sealed_case_folder(&f);
        let cased = f.disk().join("Notes");
        let planting = at_reach(f.root(), Point::CaseSecondLeg, 1, {
            let cased = cased.clone();
            move || std::fs::write(&cased, b"theirs").unwrap()
        });
        let (published, steps) = publish(&f, sealed);
        drop(planting);
        assert!(
            matches!(
                &published,
                Err(MoveFault::Unpublished {
                    error: ChanError::PathAlreadyExists(path),
                    ..
                }) if path == "Notes"
            ),
            "a new spelling taken before the second rename: {}",
            answered(&published)
        );
        assert_eq!(
            (
                std::fs::read(&cased).ok(),
                number_or_none(&f.disk().join("notes")),
                number_or_none(&f.disk().join(&reserved[0])),
            ),
            (Some(b"theirs".to_vec()), Some(folder), None),
            "the entry at the new spelling is kept, the folder is back, the private name empty"
        );
        assert_eq!(
            steps_after(&steps, Point::CaseSecondLeg),
            vec![
                step(Point::RestoreSource, "notes"),
                step(Point::RestoreSourceSync, ""),
            ],
            "the put-back's rename, then its sync"
        );
    }

    // A volume that holds the two spellings equal.
    let test = "a_case_only_folder_moves_through_its_private_name";
    if let Some(base) = crate::workspace::casefold_test_dir(test) {
        assert_case_only_folder_moves(&fixture_under(&base));
    }
}

#[cfg(unix)]
#[test]
fn a_case_only_file_without_the_native_rename_switches_its_spare() {
    use crate::move_hooks::Transition;
    let f = fixture();
    let number = number_at_path(&f.disk().join(FILE));
    let (reserved, sealed) = sealed_case(&f);
    let spare = reserved[2].clone();
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let (first, _) = publish_by_links(&f, sealed);
    assert!(
        matches!(first, Err(MoveFault::NeedsSpare(_))),
        "a change of case with no rename that refuses a name: {}",
        answered(&first)
    );
    let Err(MoveFault::NeedsSpare(mut sealed)) = first else {
        return;
    };
    let switched = sealed.switch_spare(&f.workspace);
    assert!(
        matches!(switched, Outcome::Done(())),
        "the switch: {switched:?}"
    );
    let record = record_of(&f, sealed.intent_id());
    assert_eq!(
        (
            record["private_leaf"].as_str(),
            record["case_spare"].is_null()
        ),
        (spare.strip_prefix("notes/"), true),
        "the record's private name is the spare, and it seals no spare"
    );
    let (second, _) = publish_by_links(&f, *sealed);
    let reached = log.entries();
    drop(log);
    assert!(
        moved_by(&second, MoveLeg::Link),
        "the move after the switch: {}",
        answered(&second)
    );
    let taken: Vec<Point> = reached
        .iter()
        .filter(|(point, _)| matches!(point, Point::LegTaken(_)))
        .map(|(point, _)| *point)
        .collect();
    assert_eq!(
        taken,
        vec![Point::LegTaken(MoveLeg::Link)],
        "one leg is taken, by links"
    );
    let durable = Point::Durable(Transition::SpareSwitched);
    assert_eq!(
        reached
            .iter()
            .filter(|(point, _)| *point == durable)
            .count(),
        1,
        "the switch is reached as durable once: {reached:?}"
    );
    assert_eq!(
        (
            names_in(&f.disk().join("notes")),
            number_or_none(&f.disk().join(CASED))
        ),
        (vec!["A.md".to_string()], Some(number)),
        "the new spelling alone holds the entry"
    );

    // The switch's barrier fails, and a publication is refused before any
    // leg while the switch is unsettled: the same switch again settles it,
    // and the move goes by links.
    let f = fixture();
    let (reserved, sealed) = sealed_case(&f);
    let (first, _) = publish_by_links(&f, sealed);
    assert!(
        matches!(first, Err(MoveFault::NeedsSpare(_))),
        "a change of case with no rename that refuses a name: {}",
        answered(&first)
    );
    let Err(MoveFault::NeedsSpare(mut sealed)) = first else {
        return;
    };
    let unsettled = move_hooks::fail_at(&store_root(&f), "", durable, 1);
    let switched = sealed.switch_spare(&f.workspace);
    drop(unsettled);
    assert!(
        matches!(switched, Outcome::Unknown(_)),
        "a switch whose barrier failed: {switched:?}"
    );
    let (refused, steps) = publish_by_links(&f, *sealed);
    assert!(
        matches!(refused, Err(MoveFault::Uncertain { .. })),
        "a publication while the switch is unsettled: {}",
        answered(&refused)
    );
    assert_eq!(steps, Vec::new(), "no step of a leg is reached");
    let Err(MoveFault::Uncertain { mut sealed, .. }) = refused else {
        return;
    };
    let switched = sealed.switch_spare(&f.workspace);
    assert!(
        matches!(switched, Outcome::Done(())),
        "the same switch again: {switched:?}"
    );
    assert_eq!(
        record_of(&f, sealed.intent_id())["private_leaf"].as_str(),
        reserved[2].strip_prefix("notes/"),
        "the record's private name is the spare"
    );
    let (second, _) = publish_by_links(&f, *sealed);
    assert!(
        moved_by(&second, MoveLeg::Link),
        "the move after the settled switch: {}",
        answered(&second)
    );

    // A change of case that needed its spare, then took its leg where the
    // filesystem has the rename, and whose put-back failed, its entry under
    // the private name: the spare is not switched in, and the record is
    // unchanged.
    let f = fixture();
    let (_, sealed) = sealed_case(&f);
    let (first, _) = publish_by_links(&f, sealed);
    assert!(
        matches!(first, Err(MoveFault::NeedsSpare(_))),
        "a change of case with no rename that refuses a name: {}",
        answered(&first)
    );
    let Err(MoveFault::NeedsSpare(sealed)) = first else {
        return;
    };
    let planting = at_reach(f.root(), Point::CaseSecondLeg, 1, {
        let cased = f.disk().join(CASED);
        move || std::fs::write(&cased, b"theirs").unwrap()
    });
    let failed = move_hooks::fail_at(f.root(), "", Point::RestoreSource, 1);
    let (published, _) = publish(&f, *sealed);
    drop((planting, failed));
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a put-back that failed: {}",
        answered(&published)
    );
    let Err(MoveFault::Uncertain { mut sealed, .. }) = published else {
        return;
    };
    let path = store_root(&f).join(format!("moves/{}.json", sealed.intent_id()));
    let before = std::fs::read(&path).ok();
    let switched = sealed.switch_spare(&f.workspace);
    assert!(
        matches!(switched, Outcome::NotDone(_)),
        "a switch after an uncertain move: {switched:?}"
    );
    assert_eq!(
        std::fs::read(&path).ok(),
        before,
        "the record's bytes are unchanged"
    );
}

#[cfg(unix)]
#[test]
fn a_swapped_in_source_is_put_back_in_the_same_call() {
    for sync_fails in [false, true] {
        let arm = if sync_fails {
            "with the source folder's sync failing"
        } else {
            "with every sync made"
        };
        let f = fixture();
        let source = f.disk().join(FILE);
        let (reserved, sealed) = sealed_file(&f, BESIDE);
        let private = reserved[0].clone();
        let theirs = f.disk().join("theirs.md");
        std::fs::write(&theirs, b"theirs").unwrap();
        let planted = number_at_path(&theirs);
        let swapping = at_reach(f.root(), Point::Detach, 1, {
            let (source, aside) = (source.clone(), f.disk().join("aside.md"));
            move || {
                std::fs::rename(&source, &aside).unwrap();
                std::fs::rename(&theirs, &source).unwrap();
            }
        });
        let failed = sync_fails.then(|| move_hooks::fail_at(f.root(), "", Point::DetachSync, 1));
        let (published, steps) = publish_by_links(&f, sealed);
        drop((swapping, failed));
        assert!(
            matches!(
                published,
                Err(MoveFault::Unpublished {
                    error: ChanError::WriteConflict { .. },
                    ..
                })
            ),
            "{arm}: a source swapped after its recheck: {}",
            answered(&published)
        );
        assert_eq!(
            file_or_none(&source),
            (Some(b"theirs".to_vec()), Some(planted)),
            "{arm}: the other file is back at the source's name"
        );
        assert_eq!(
            (
                number_or_none(&f.disk().join(&private)),
                number_or_none(&f.disk().join(BESIDE))
            ),
            (None, None),
            "{arm}: the private name and the destination hold nothing"
        );
        assert_eq!(
            steps_after(&steps, Point::DetachSync),
            vec![
                step(Point::RestoreSource, FILE),
                step(Point::RestoreSourceSync, "notes"),
                step(Point::PrivateRemove, &private),
                step(Point::PrivateRemoveSync, "notes"),
            ],
            "{arm}: the put-back's steps, each with its sync"
        );
    }

    // The rename onto the private name answers an error, another program's
    // file having taken the source's name and then the private name: that
    // file is put back.
    let f = fixture();
    let source = f.disk().join(FILE);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let private = f.disk().join(&reserved[0]);
    let theirs = f.disk().join("theirs.md");
    std::fs::write(&theirs, b"theirs").unwrap();
    let planted = number_at_path(&theirs);
    let taking = at_reach(f.root(), Point::Detach, 1, {
        let (source, aside, private) = (source.clone(), f.disk().join("aside.md"), private.clone());
        move || {
            std::fs::rename(&source, &aside).unwrap();
            std::fs::rename(&theirs, &private).unwrap();
        }
    });
    let (published, _) = publish_by_links(&f, sealed);
    drop(taking);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::WriteConflict { .. },
                ..
            })
        ),
        "a rename that failed with another file at the private name: {}",
        answered(&published)
    );
    assert_eq!(
        (file_or_none(&source), number_or_none(&private)),
        ((Some(b"theirs".to_vec()), Some(planted)), None),
        "the other file is at the source's name, and the private name holds nothing"
    );

    // Another program puts a symbolic link at the source's name after its
    // recheck: the rename takes the link to the private name, and it is
    // put back and unlinked there by its number and its kind.
    let f = fixture();
    let source = f.disk().join(FILE);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let link = f.disk().join("link.md");
    std::os::unix::fs::symlink("nowhere.md", &link).unwrap();
    let linked = number_at_path(&link);
    let swapping = at_reach(f.root(), Point::Detach, 1, {
        let (source, aside) = (source.clone(), f.disk().join("aside.md"));
        move || {
            std::fs::rename(&source, &aside).unwrap();
            std::fs::rename(&link, &source).unwrap();
        }
    });
    let (published, _) = publish_by_links(&f, sealed);
    drop(swapping);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::WriteConflict { .. },
                ..
            })
        ),
        "a symbolic link swapped in after the recheck: {}",
        answered(&published)
    );
    assert_eq!(
        (
            std::fs::read_link(&source).ok(),
            number_or_none(&source),
            number_or_none(&f.disk().join(&reserved[0]))
        ),
        (
            Some(std::path::PathBuf::from("nowhere.md")),
            Some(linked),
            None
        ),
        "the link is back at the source's name with its number, and the private name holds nothing"
    );

    // The probe's link fails, the source's name having emptied and another
    // program's file having taken the private name: no rename was issued,
    // so nothing is put back, and that file is kept.
    let f = fixture();
    let source = f.disk().join(FILE);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let private = f.disk().join(&reserved[0]);
    let theirs = f.disk().join("theirs.md");
    std::fs::write(&theirs, b"theirs").unwrap();
    let planted = number_at_path(&theirs);
    let taking = at_reach(f.root(), Point::ProbeLink, 1, {
        let (source, aside, private) = (source.clone(), f.disk().join("aside.md"), private.clone());
        move || {
            std::fs::rename(&source, &aside).unwrap();
            std::fs::rename(&theirs, &private).unwrap();
        }
    });
    let (published, steps) = publish_by_links(&f, sealed);
    drop(taking);
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a probe link that failed with another file at the private name: {}",
        answered(&published)
    );
    assert_eq!(
        (file_or_none(&private), number_or_none(&source)),
        ((Some(b"theirs".to_vec()), Some(planted)), None),
        "the other file is kept at the private name, and the source's name holds nothing"
    );
    assert_eq!(
        steps_after(&steps, Point::ProbeLink),
        Vec::new(),
        "nothing is put back"
    );

    // The rename onto the private name fails while another program's
    // folder has the source's name and its file the private name: the
    // source's name is not empty, so nothing is put back.
    let f = fixture();
    let source = f.disk().join(FILE);
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let private = f.disk().join(&reserved[0]);
    let theirs = f.disk().join("theirs.md");
    std::fs::write(&theirs, b"theirs").unwrap();
    let planted = number_at_path(&theirs);
    let taking = at_reach(f.root(), Point::Detach, 1, {
        let (source, aside, private) = (source.clone(), f.disk().join("aside.md"), private.clone());
        move || {
            std::fs::rename(&source, &aside).unwrap();
            std::fs::create_dir(&source).unwrap();
            std::fs::rename(&theirs, &private).unwrap();
        }
    });
    let (published, steps) = publish_by_links(&f, sealed);
    drop(taking);
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a rename that failed with a folder at the source's name: {}",
        answered(&published)
    );
    assert_eq!(
        (file_or_none(&private), source.is_dir()),
        ((Some(b"theirs".to_vec()), Some(planted)), true),
        "the other file is kept at the private name, and the folder at the source's name"
    );
    assert_eq!(
        steps_after(&steps, Point::Detach),
        Vec::new(),
        "nothing is put back"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_rename_is_unpublished_only_on_evidence() {
    // The rename is made and its call answers an error: the destination
    // holds the entry, and the move goes on.
    let f = fixture();
    let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
    let number = number_at_path(&source);
    let (_, sealed) = sealed_file(&f, BESIDE);
    let renaming = acting_at(f.root(), Point::NativeRename, 1, {
        let (source, destination) = (source.clone(), destination.clone());
        move || {
            std::fs::rename(&source, &destination)?;
            Err(std::io::Error::other("a test fails a rename it made"))
        }
    });
    let (published, _) = publish(&f, sealed);
    drop(renaming);
    assert!(
        moved_by(&published, MoveLeg::Native),
        "a rename that landed and answered an error: {}",
        answered(&published)
    );
    assert_eq!(
        (
            number_or_none(&destination),
            names_in(&f.disk().join("notes"))
        ),
        (Some(number), vec!["b.md".to_string()]),
        "the destination holds the entry, and nothing else is left"
    );

    // The call answers an error and renames nothing.
    let f = fixture();
    let (source, destination) = (f.disk().join(FILE), f.disk().join(BESIDE));
    let number = number_at_path(&source);
    let (_, sealed) = sealed_file(&f, BESIDE);
    let failed = move_hooks::fail_at(f.root(), "", Point::NativeRename, 1);
    let (published, _) = publish(&f, sealed);
    drop(failed);
    assert!(
        matches!(
            published,
            Err(MoveFault::Unpublished {
                error: ChanError::Io(_),
                ..
            })
        ),
        "a rename that moved nothing: {}",
        answered(&published)
    );
    assert_eq!(
        (number_or_none(&source), number_or_none(&destination)),
        (Some(number), None),
        "the source holds its entry, the destination nothing"
    );
}

#[cfg(unix)]
#[test]
fn a_sealed_move_unwinds_to_nothing_or_refuses() {
    let standing = |f: &Fixture, private: &str| {
        (
            records(f),
            file_or_none(&f.disk().join(FILE)),
            number_or_none(&f.disk().join(private)),
            number_or_none(&f.disk().join(BESIDE)),
        )
    };

    // A destination taken after the detach: the source was put back, and
    // the move unwinds to nothing.
    let f = fixture();
    let before = file_or_none(&f.disk().join(FILE));
    let (_, sealed) = sealed_file(&f, BESIDE);
    let taking = at_reach(f.root(), Point::LinkDest, 1, {
        let destination = f.disk().join(BESIDE);
        move || std::fs::write(&destination, b"theirs").unwrap()
    });
    let (published, _) = publish_by_links(&f, sealed);
    drop(taking);
    assert!(
        matches!(published, Err(MoveFault::Unpublished { .. })),
        "a destination taken after the detach: {}",
        answered(&published)
    );
    let Err(MoveFault::Unpublished { sealed, .. }) = published else {
        return;
    };
    let unwound = sealed.unwind(&f.workspace);
    assert!(unwound.is_ok(), "the unwind: {}", answered(&unwound));
    assert_eq!(records(&f), Vec::<String>::new(), "no record is left");
    assert!(no_intents(&f), "the store answers no move");
    assert_eq!(
        (
            names_in(&f.disk().join("notes")),
            file_or_none(&f.disk().join(FILE))
        ),
        (vec!["a.md".to_string(), "b.md".to_string()], before),
        "no placeholder, the source intact, the other file at the destination"
    );

    // The source's folder cannot be synced after the detach: the entry is
    // under the private name, and the unwind refuses.
    let f = fixture();
    let number = number_at_path(&f.disk().join(FILE));
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let private = reserved[0].clone();
    let failed = move_hooks::fail_at(f.root(), "", Point::DetachSync, 1);
    let (published, _) = publish_by_links(&f, sealed);
    drop(failed);
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a detach whose folder was not synced: {}",
        answered(&published)
    );
    let Err(MoveFault::Uncertain { sealed, .. }) = published else {
        return;
    };
    let left = standing(&f, &private);
    assert_eq!(left.2, Some(number), "the entry is under the private name");
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "the unwind of an entry under its private name: {}",
        answered(&unwound)
    );
    assert_eq!(
        standing(&f, &private),
        left,
        "the private name, the record and the destination are as they were"
    );

    // The destination's folder cannot be synced after the rename: the
    // entry is at the destination and the placeholder at the private
    // name, and only the unwind's proof refuses. Then the same with
    // another program's file at the source's name, where the look at the
    // destination alone refuses.
    for theirs_at_source in [false, true] {
        let arm = if theirs_at_source {
            "another file at the source's name"
        } else {
            "the source's name empty"
        };
        let f = fixture();
        let number = number_at_path(&f.disk().join(FILE));
        let (reserved, sealed) = sealed_file(&f, BESIDE);
        let private = reserved[0].clone();
        let placeholder = number_or_none(&f.disk().join(&private));
        let failed = move_hooks::fail_at(f.root(), "", Point::NativeDestSync, 1);
        let (published, _) = publish(&f, sealed);
        drop(failed);
        assert!(
            matches!(published, Err(MoveFault::Uncertain { .. })),
            "{arm}: a rename whose destination folder was not synced: {}",
            answered(&published)
        );
        let Err(MoveFault::Uncertain { sealed, .. }) = published else {
            return;
        };
        if theirs_at_source {
            std::fs::write(f.disk().join(FILE), b"theirs").unwrap();
        }
        let left = standing(&f, &private);
        assert_eq!(
            (left.2, left.3),
            (placeholder, Some(number)),
            "{arm}: the placeholder at the private name, the entry at the destination"
        );
        let unwound = sealed.unwind(&f.workspace);
        assert!(
            matches!(unwound, Err(MoveFault::Uncertain { .. })),
            "{arm}: the unwind of a move that landed: {}",
            answered(&unwound)
        );
        assert_eq!(
            standing(&f, &private),
            left,
            "{arm}: the placeholder, the record, the source and the destination are as they were"
        );
    }

    // A probe link is left: the unwind unlinks it only after the source's
    // folder is synced.
    let f = fixture();
    let (reserved, sealed) = sealed_file(&f, BESIDE);
    let probe = reserved[1].clone();
    let failed = move_hooks::fail_at(f.root(), "", Point::ProbeRemove, 1);
    let (published, _) = publish_by_links(&f, sealed);
    drop(failed);
    assert!(
        matches!(published, Err(MoveFault::Unpublished { .. })),
        "a probe that could not be unlinked: {}",
        answered(&published)
    );
    let Err(MoveFault::Unpublished { sealed, .. }) = published else {
        return;
    };
    assert!(
        f.disk().join(&probe).exists(),
        "the probe's link is left at {probe}"
    );
    let log = move_hooks::log(&[f.root()]);
    let unwound = sealed.unwind(&f.workspace);
    let reached = log.entries();
    drop(log);
    assert!(unwound.is_ok(), "the unwind: {}", answered(&unwound));
    let synced = reached_at(&reached, Point::VisibleSync, |item| item == "notes");
    let removed = reached_at(&reached, Point::ProbeRemove, |item| item == probe);
    assert!(
        matches!((synced, removed), (Some(synced), Some(removed)) if synced < removed),
        "the source's folder is synced before the probe is unlinked: {reached:?}"
    );
    assert_eq!(
        (records(&f), f.disk().join(&probe).exists()),
        (Vec::<String>::new(), false),
        "no record and no probe link are left"
    );

    // The leg's sync of the probe's removal fails: the unwind syncs it
    // before the record goes, and refuses while that sync fails.
    let f = fixture();
    let (_, sealed) = sealed_file(&f, BESIDE);
    let record = format!("moves/{}.json", sealed.intent_id());
    let failed = move_hooks::fail_at(f.root(), "", Point::ProbeRemoveSync, 1);
    let (published, _) = publish_by_links(&f, sealed);
    drop(failed);
    assert!(
        matches!(published, Err(MoveFault::Unpublished { .. })),
        "a probe removal that was not synced: {}",
        answered(&published)
    );
    let Err(MoveFault::Unpublished { sealed, .. }) = published else {
        return;
    };
    let failed = move_hooks::fail_at(f.root(), "", Point::ProbeRemoveSync, 1);
    let unwound = sealed.unwind(&f.workspace);
    drop(failed);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "an unwind whose probe folder's sync fails: {}",
        answered(&unwound)
    );
    assert_eq!(records(&f), vec![record], "the record is at its name");
    let Err(MoveFault::Uncertain { sealed, .. }) = unwound else {
        return;
    };
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        unwound.is_ok(),
        "the same call again: {}",
        answered(&unwound)
    );
    assert_eq!(records(&f), Vec::<String>::new(), "no record is left");

    // A change of a folder's case whose second rename is refused and whose
    // put-back's sync fails: the unwind syncs the folder before the record
    // goes, and refuses while that sync fails.
    let f = fixture();
    if folds(&f) {
        return;
    }
    let folder = number_at_path(&f.disk().join("notes"));
    let (_, sealed) = sealed_case_folder(&f);
    let record = format!("moves/{}.json", sealed.intent_id());
    let planting = at_reach(f.root(), Point::CaseSecondLeg, 1, {
        let cased = f.disk().join("Notes");
        move || std::fs::write(&cased, b"theirs").unwrap()
    });
    let failed = move_hooks::fail_at(f.root(), "", Point::RestoreSourceSync, 1);
    let (published, _) = publish(&f, sealed);
    drop((planting, failed));
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a put-back whose sync failed: {}",
        answered(&published)
    );
    let Err(MoveFault::Uncertain { sealed, .. }) = published else {
        return;
    };
    let failed = move_hooks::fail_at(f.root(), "", Point::PlaceholderRemoveSync, 1);
    let unwound = sealed.unwind(&f.workspace);
    drop(failed);
    assert!(
        matches!(unwound, Err(MoveFault::Uncertain { .. })),
        "an unwind whose folder's sync fails: {}",
        answered(&unwound)
    );
    assert_eq!(records(&f), vec![record], "the record is at its name");
    let Err(MoveFault::Uncertain { sealed, .. }) = unwound else {
        return;
    };
    let unwound = sealed.unwind(&f.workspace);
    assert!(
        unwound.is_ok(),
        "the same call again: {}",
        answered(&unwound)
    );
    assert_eq!(
        (records(&f), number_or_none(&f.disk().join("notes"))),
        (Vec::<String>::new(), Some(folder)),
        "no record is left, and the folder is at its source spelling"
    );
}

/// The root of the histories of the fixture's file in its store, the root
/// of the histories of [`BESIDE`], the directory of the two, and the
/// directory of the store where a root waits between its two renames.
const ROOT: &str = "lineage/d/notes/f/a.md";
const BESIDE_ROOT: &str = "lineage/d/notes/f/b.md";
const ROOT_DIR: &str = "lineage/d/notes/f";
const BETWEEN_DIR: &str = "moves-tmp";

/// The fixture's file moved to `to` and published, its manifest declaring
/// its history and whether the root of its histories goes through a name
/// `between`.
#[track_caller]
fn published_to(f: &Fixture, to: &str, between: bool) -> PublishedMove {
    let manifest = MoveManifest {
        lineage_tmp: between,
        ..carrying(FILE, to, None)
    };
    published_with(f, to, manifest)
}

/// The fixture's file moved to `to` and published, its manifest
/// representing the file and declaring no history of it.
#[track_caller]
fn published_bare(f: &Fixture, to: &str) -> PublishedMove {
    let manifest = MoveManifest {
        sources: carrying(FILE, to, None).sources,
        ..MoveManifest::default()
    };
    published_with(f, to, manifest)
}

/// The fixture's file moved to `to` with `manifest`, and published.
#[track_caller]
fn published_with(f: &Fixture, to: &str, manifest: MoveManifest) -> PublishedMove {
    let plan = stable(f, FILE, to);
    let evidence = plan
        .read_sources(&f.workspace, manifest)
        .unwrap_or_else(|error| panic!("reading the sources of {FILE}: {error}"));
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("{FILE} was not sealed: {fault:?}"));
    let published = f.workspace.publish_move(sealed);
    published.unwrap_or_else(|fault| panic!("{FILE} was not published: {fault:?}"))
}

/// The name the root of the histories of `published` goes through where
/// its manifest declares one: the move's own, in the store's
/// [`BETWEEN_DIR`].
fn root_between(published: &PublishedMove) -> String {
    format!("{BETWEEN_DIR}/{}-root", published.intent().intent_id())
}

/// The names in the fixture's store's [`BETWEEN_DIR`], sorted, or `None`
/// where that directory is not there.
fn between_left(f: &Fixture) -> Option<Vec<String>> {
    let dir = store_root(f).join(BETWEEN_DIR);
    dir.is_dir().then(|| names_in(&dir))
}

/// Make the root of the histories of the fixture's file in its store, a
/// directory holding a record, and answer its number.
fn make_root(f: &Fixture) -> FileNumber {
    let root = store_root(f).join(ROOT);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("record"), b"history").unwrap();
    number_at_path(&root)
}

/// The number of what each of the store-relative `names` holds in the
/// fixture's store.
fn held_at(f: &Fixture, names: &[&str]) -> Vec<Option<FileNumber>> {
    let store = store_root(f);
    let held = names.iter().map(|name| number_or_none(&store.join(name)));
    held.collect()
}

/// Every entry under the directory `top`, by its path below `top` and what
/// it is: a directory, a file with its bytes or a link with its target,
/// sorted; nothing is followed, and a directory that cannot be listed is
/// named as one.
fn tree_at(top: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![(top.to_path_buf(), String::new())];
    while let Some((dir, rel)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            found.push(format!("{rel}/ cannot be listed"));
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                found.push(format!("{rel}/ cannot be listed whole"));
                continue;
            };
            let name = format!("{rel}/{}", entry.file_name().to_string_lossy());
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    found.push(format!("{name}/"));
                    pending.push((path, name));
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    found.push(format!("{name} -> {:?}", std::fs::read_link(&path).ok()));
                }
                Ok(_) => found.push(format!("{name} = {:?}", std::fs::read(&path).ok())),
                Err(_) => found.push(format!("{name} is gone")),
            }
        }
    }
    found.sort();
    found
}

/// The removals of empty directories and their syncs, as `log` holds them.
fn prune_steps(log: &move_hooks::Log) -> Vec<(Point, String)> {
    use crate::sidecar_store::stages::Stage;
    let kept = |point: &Point| matches!(point, Point::Store(Stage::PruneRemove | Stage::PruneSync));
    let entries = log.entries().into_iter();
    entries.filter(|(point, _)| kept(point)).collect()
}

/// The barrier's stages, the root's renames and its install, as `log`
/// holds them.
fn root_steps(log: &move_hooks::Log) -> Vec<(Point, String)> {
    use crate::sidecar_store::stages::Stage;
    let kept = |point: &Point| {
        matches!(
            point,
            Point::Store(
                Stage::TreeRename | Stage::PlacedLook | Stage::PlacedSync | Stage::PlacedEnd
            ) | Point::RootInstalled
        )
    };
    let entries = log.entries().into_iter();
    entries.filter(|(point, _)| kept(point)).collect()
}

#[test]
fn a_lineage_root_resumes_from_its_intermediate() {
    use crate::sidecar_store::stages::Stage;
    let store = |stage: Stage, item: &str| (Point::Store(stage), item.to_string());

    // The root goes through the move's own name in the store's
    // `moves-tmp`, which is not there yet: the first rename makes it, and
    // syncs the store's root, before it renames. An error at the second
    // rename leaves the root at the name between, as a kill between the
    // two renames does, and the same call again takes it on and leaves
    // `moves-tmp` empty.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, true);
    let tmp = root_between(&published);
    let names = [ROOT, tmp.as_str(), BESIDE_ROOT];
    let root = make_root(&f);
    assert_eq!(between_left(&f), None, "no move has made `moves-tmp` yet");
    let scope = store_root(&f);
    let log = move_hooks::log(&[scope.as_path()]);
    let failing = move_hooks::fail_at(&scope, &tmp, Point::Store(Stage::TreeRename), 1);
    let answer = published.install_root(&f.workspace);
    drop(failing);
    let making = |point: &Point| {
        matches!(
            point,
            Point::Store(Stage::WalkMkdir | Stage::WalkSync | Stage::TreeRename)
        )
    };
    let entries = log.entries().into_iter();
    let first: Vec<_> = entries.filter(|(point, _)| making(point)).take(3).collect();
    drop(log);
    assert_eq!(
        first,
        vec![
            store(Stage::WalkMkdir, BETWEEN_DIR),
            store(Stage::WalkSync, ""),
            store(Stage::TreeRename, ROOT),
        ],
        "the first rename makes `moves-tmp` and syncs the store's root before it renames"
    );
    assert!(
        matches!(answer, Outcome::Unknown(_)),
        "a second rename not made after the first is uncertain: {answer:?}"
    );
    assert_eq!(held_at(&f, &names), [None, Some(root), None]);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "the root at its name between is taken on: {answer:?}"
    );
    assert_eq!(
        held_at(&f, &names),
        [None, None, Some(root)],
        "the root is at its destination's name alone"
    );
    assert_eq!(
        between_left(&f),
        Some(Vec::new()),
        "`moves-tmp` is left empty"
    );

    // The root at the source, and at the destination's name a tree of
    // directories with one file deep inside it, or on Unix a link in its
    // place to an empty directory of the tree: nothing moves and nothing
    // is removed.
    let inside: &[&str] = if cfg!(unix) {
        &["record", "link"]
    } else {
        &["record"]
    };
    for &inside in inside {
        let f = fixture();
        let mut published = published_to(&f, BESIDE, true);
        let tmp = root_between(&published);
        let names = [ROOT, tmp.as_str(), BESIDE_ROOT];
        let root = make_root(&f);
        let theirs = store_root(&f).join(BESIDE_ROOT);
        for dir in ["a/b/c", "a/b/d/e", "x"] {
            std::fs::create_dir_all(theirs.join(dir)).unwrap();
        }
        let deep = theirs.join("a/b").join(inside);
        if inside == "link" {
            #[cfg(unix)]
            std::os::unix::fs::symlink("c", &deep).unwrap();
        } else {
            std::fs::write(&deep, b"their history").unwrap();
        }
        let number = number_at_path(&theirs);
        let before = tree_at(&theirs);
        let log = move_hooks::log(&[f.root(), &store_root(&f)]);
        let answer = published.install_root(&f.workspace);
        assert!(
            matches!(answer, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
            "a destination's name that holds a tree with a {inside} in it refuses the root: \
             {answer:?}"
        );
        assert_eq!(
            held_at(&f, &names),
            [Some(root), None, Some(number)],
            "nothing moved ({inside})"
        );
        assert_eq!(
            tree_at(&theirs),
            before,
            "every directory of the tree and its {inside} are still there"
        );
        assert_eq!(
            (root_steps(&log), prune_steps(&log)),
            (Vec::new(), Vec::new()),
            "no rename, no removal and no install ({inside})"
        );
        drop(log);
    }

    // A regular file at the destination's name, no other name holding
    // anything, while the root goes through a name between: the root of
    // histories is a directory, so no move of it put a file there. The
    // file is refused by its name, nothing is installed and nothing at the
    // three names moves.
    {
        let f = fixture();
        let mut published = published_to(&f, BESIDE, true);
        let tmp = root_between(&published);
        let names = [ROOT, tmp.as_str(), BESIDE_ROOT];
        let store = store_root(&f);
        std::fs::create_dir_all(store.join(ROOT_DIR)).unwrap();
        std::fs::write(store.join(BESIDE_ROOT), b"their record").unwrap();
        let number = number_at_path(&store.join(BESIDE_ROOT));
        let log = move_hooks::log(&[f.root(), &store]);
        let answer = published.install_root(&f.workspace);
        let steps = (root_steps(&log), prune_steps(&log));
        drop(log);
        assert!(
            matches!(
                &answer,
                Outcome::NotDone(ChanError::PathAlreadyExists(name)) if name == BESIDE_ROOT
            ),
            "a regular file at the destination's name is refused as the root: {answer:?}"
        );
        assert_eq!(
            steps,
            (Vec::new(), Vec::new()),
            "no rename, no removal and no install of a regular file"
        );
        assert_eq!(
            held_at(&f, &names),
            [None, None, Some(number)],
            "nothing at the three names moved"
        );
        assert_eq!(
            std::fs::read(store.join(BESIDE_ROOT)).ok(),
            Some(b"their record".to_vec()),
            "the file at the destination's name holds what it held"
        );
    }

    // The same where the root's two names are in two directories and
    // nothing goes between.
    {
        let f = fixture();
        std::fs::create_dir(f.disk().join("papers")).unwrap();
        let mut published = published_to(&f, "papers/a.md", false);
        let elsewhere = "lineage/d/papers/f/a.md";
        let names = [ROOT, elsewhere];
        let store = store_root(&f);
        std::fs::create_dir_all(store.join("lineage/d/papers/f")).unwrap();
        std::fs::write(store.join(elsewhere), b"their record").unwrap();
        let number = number_at_path(&store.join(elsewhere));
        let log = move_hooks::log(&[f.root(), &store]);
        let answer = published.install_root(&f.workspace);
        let steps = (root_steps(&log), prune_steps(&log));
        drop(log);
        assert!(
            matches!(
                &answer,
                Outcome::NotDone(ChanError::PathAlreadyExists(name)) if name == elsewhere
            ),
            "a regular file at the destination's name is refused as the root: {answer:?}"
        );
        assert_eq!(
            steps,
            (Vec::new(), Vec::new()),
            "no rename, no removal and no install of a regular file"
        );
        assert_eq!(
            held_at(&f, &names),
            [None, Some(number)],
            "nothing at the two names moved"
        );
        assert_eq!(
            std::fs::read(store.join(elsewhere)).ok(),
            Some(b"their record".to_vec()),
            "the file at the destination's name holds what it held"
        );
    }

    // A move that declares no history moves no root: a directory at the
    // source's name and another at the destination's, one empty and one
    // holding a file, are left as they are, and nothing of the store is
    // reached before the install.
    for full in [ROOT, BESIDE_ROOT] {
        let f = fixture();
        let mut published = published_bare(&f, BESIDE);
        let store = store_root(&f);
        for name in [ROOT, BESIDE_ROOT] {
            std::fs::create_dir_all(store.join(name)).unwrap();
        }
        std::fs::write(store.join(full).join("record"), b"history").unwrap();
        let names = [ROOT, BESIDE_ROOT];
        let held = held_at(&f, &names);
        let trees = names.map(|name| tree_at(&store.join(name)));
        let log = move_hooks::log(&[f.root(), &store]);
        let answer = published.install_root(&f.workspace);
        assert!(
            matches!(answer, Outcome::Done(())),
            "a move that declares no history is done ({full} holds a file): {answer:?}"
        );
        assert_eq!(
            log.entries(),
            vec![(Point::RootInstalled, FILE.to_string())],
            "nothing of the store is reached before the install ({full} holds a file)"
        );
        drop(log);
        assert_eq!(
            held_at(&f, &names),
            held,
            "both directories are at their names ({full} holds a file)"
        );
        assert_eq!(
            names.map(|name| tree_at(&store.join(name))),
            trees,
            "and hold what they held ({full} holds a file)"
        );
    }

    // The same for a change of the case of the name, with the histories of
    // another document beside the source's name: they are where they were,
    // byte for byte, and nothing of the store is reached.
    #[cfg(unix)]
    {
        let f = fixture();
        let fed = move_hooks::feed_case_only(f.root(), FILE);
        let mut published = published_bare(&f, CASED);
        drop(fed);
        let store = store_root(&f);
        let theirs = store.join(BESIDE_ROOT);
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("record"), b"their history").unwrap();
        std::fs::write(theirs.join("tail"), b"their tail").unwrap();
        let number = number_at_path(&theirs);
        let before = tree_at(&theirs);
        let log = move_hooks::log(&[f.root(), &store]);
        let answer = published.install_root(&f.workspace);
        assert!(
            matches!(answer, Outcome::Done(())),
            "a change of case that declares no history is done: {answer:?}"
        );
        assert_eq!(
            log.entries(),
            vec![(Point::RootInstalled, FILE.to_string())],
            "nothing of the store is reached before the install of a change of case"
        );
        drop(log);
        assert_eq!(
            held_at(&f, &[ROOT, BESIDE_ROOT, "lineage/d/notes/f/A.md"]),
            [None, Some(number), None],
            "the neighbour's histories stay at their name"
        );
        assert_eq!(tree_at(&theirs), before, "and hold what they held");
    }

    // A root found at its destination's name, with or without a name
    // between, after an error at the sync of the directory it entered: the
    // call is uncertain until the barrier answers in a call of its own.
    let arms = [
        ("papers/a.md", false, "lineage/d/papers/f/a.md"),
        (BESIDE, true, BESIDE_ROOT),
    ];
    for (to, between, at) in arms {
        let f = fixture();
        std::fs::create_dir(f.disk().join("papers")).unwrap();
        let mut published = published_to(&f, to, between);
        let tmp = root_between(&published);
        let root = make_root(&f);
        let parent = at.rsplit_once('/').map_or("", |(parent, _)| parent);
        let failing = move_hooks::fail_at(&store_root(&f), at, Point::Store(Stage::TreeToSync), 1);
        let answer = published.install_root(&f.workspace);
        drop(failing);
        assert!(
            matches!(answer, Outcome::Unknown(_)),
            "a rename whose sync failed is uncertain ({to}): {answer:?}"
        );
        assert_eq!(number_or_none(&store_root(&f).join(at)), Some(root));
        assert_eq!(number_or_none(&store_root(&f).join(ROOT)), None);

        let log = move_hooks::log(&[f.root(), &store_root(&f)]);
        let failing =
            move_hooks::fail_at(&store_root(&f), parent, Point::Store(Stage::PlacedSync), 1);
        let answer = published.install_root(&f.workspace);
        drop(failing);
        assert!(
            matches!(answer, Outcome::Unknown(_)),
            "a root found in place whose barrier failed is uncertain again ({to}): {answer:?}"
        );
        let steps = root_steps(&log);
        assert!(
            !steps
                .iter()
                .any(|(point, _)| *point == Point::RootInstalled),
            "nothing is installed before the barrier answers ({to}): {steps:?}"
        );
        drop(log);
        let log = move_hooks::log(&[f.root(), &store_root(&f)]);
        let mut parts = published.verified_parts(&f.workspace);
        let (first, then) = (parts.next_part(), parts.next_part());
        let versions = std::collections::HashMap::from([(FILE.to_string(), None)]);
        let marked = published.mark_installed(&f.workspace, &versions);
        let reached = log.entries();
        drop(log);
        assert!(
            matches!((&first, &then), (Some(Err(_)), None)),
            "no part is verified before the root is installed ({to}): {first:?}, {then:?}"
        );
        assert!(
            matches!(marked, Outcome::NotDone(_)),
            "the installed switch waits for the root ({to}): {marked:?}"
        );
        assert_eq!(reached, Vec::new(), "nothing is read or written ({to})");

        let log = move_hooks::log(&[f.root(), &store_root(&f)]);
        let answer = published.install_root(&f.workspace);
        assert!(
            matches!(answer, Outcome::Done(())),
            "the barrier answers ({to}): {answer:?}"
        );
        let mut looked = vec![at, ROOT];
        if between {
            looked.push(tmp.as_str());
        }
        let mut expected: Vec<(Point, String)> = Vec::new();
        expected.extend(looked.iter().map(|name| store(Stage::PlacedLook, name)));
        expected.push(store(Stage::PlacedSync, parent));
        if parent != ROOT_DIR {
            expected.push(store(Stage::PlacedSync, ROOT_DIR));
        }
        if between {
            expected.push(store(Stage::PlacedSync, BETWEEN_DIR));
        }
        expected.extend(looked.iter().map(|name| store(Stage::PlacedEnd, name)));
        expected.push((Point::RootInstalled, FILE.to_string()));
        assert_eq!(
            root_steps(&log),
            expected,
            "the barrier looks, syncs each directory and looks again before the install ({to})"
        );
        assert_eq!(number_or_none(&store_root(&f).join(at)), Some(root));
    }

    // A root left at the name between by an error at the first rename's
    // sync: the second rename waits for the barrier, and the root then
    // leaves `moves-tmp` empty.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, true);
    let tmp = root_between(&published);
    let names = [ROOT, tmp.as_str(), BESIDE_ROOT];
    let root = make_root(&f);
    let failing = move_hooks::fail_at(&store_root(&f), ROOT, Point::Store(Stage::TreeFromSync), 1);
    let answer = published.install_root(&f.workspace);
    drop(failing);
    assert!(
        matches!(answer, Outcome::Unknown(_)),
        "a rename whose sync failed is uncertain: {answer:?}"
    );
    assert_eq!(held_at(&f, &names), [None, Some(root), None]);
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let failing = move_hooks::fail_at(
        &store_root(&f),
        ROOT_DIR,
        Point::Store(Stage::PlacedSync),
        1,
    );
    let answer = published.install_root(&f.workspace);
    drop(failing);
    assert!(
        matches!(answer, Outcome::Unknown(_)),
        "a root at its name between whose barrier failed is uncertain again: {answer:?}"
    );
    let steps = root_steps(&log);
    assert!(
        !steps.iter().any(|(point, _)| {
            matches!(
                point,
                Point::Store(Stage::TreeRename) | Point::RootInstalled
            )
        }),
        "the second rename is not issued before the barrier answers: {steps:?}"
    );
    drop(log);
    assert_eq!(held_at(&f, &names), [None, Some(root), None]);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "the barrier answers and the second rename is made: {answer:?}"
    );
    assert_eq!(held_at(&f, &names), [None, None, Some(root)]);
    assert_eq!(
        between_left(&f),
        Some(Vec::new()),
        "`moves-tmp` is left empty"
    );

    // No name holds the root: its absence is made durable, and the install
    // is done once.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, false);
    std::fs::create_dir_all(store_root(&f).join(ROOT_DIR)).unwrap();
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "a root at no name is done: {answer:?}"
    );
    assert_eq!(
        root_steps(&log),
        vec![
            store(Stage::PlacedLook, ROOT),
            store(Stage::PlacedLook, BESIDE_ROOT),
            store(Stage::PlacedSync, ROOT_DIR),
            store(Stage::PlacedEnd, ROOT),
            store(Stage::PlacedEnd, BESIDE_ROOT),
            (Point::RootInstalled, FILE.to_string()),
        ],
        "the directory of the two names is synced before the install"
    );
    drop(log);
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "an installed root is done again: {answer:?}"
    );
    assert_eq!(log.entries(), Vec::new(), "and nothing is reached");
    drop(log);

    // The store holds no directory of histories at all: the absence is
    // made durable by syncing the deepest directory that exists, the
    // store's own.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, false);
    assert!(
        std::fs::symlink_metadata(store_root(&f).join("lineage")).is_err(),
        "the store holds no histories"
    );
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "a root with no directory of histories is done: {answer:?}"
    );
    assert_eq!(
        root_steps(&log),
        vec![
            store(Stage::PlacedLook, ROOT),
            store(Stage::PlacedLook, BESIDE_ROOT),
            store(Stage::PlacedSync, ""),
            store(Stage::PlacedEnd, ROOT),
            store(Stage::PlacedEnd, BESIDE_ROOT),
            (Point::RootInstalled, FILE.to_string()),
        ],
        "the store's own directory is synced before the install"
    );
    drop(log);

    // The first rename's call fails with nothing renamed: nothing moved,
    // and the call is not done.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, true);
    let tmp = root_between(&published);
    let names = [ROOT, tmp.as_str(), BESIDE_ROOT];
    let root = make_root(&f);
    let failing = move_hooks::fail_at(&store_root(&f), ROOT, Point::Store(Stage::TreeRename), 1);
    let answer = published.install_root(&f.workspace);
    drop(failing);
    assert!(
        matches!(answer, Outcome::NotDone(_)),
        "a first rename that failed with nothing renamed is not done: {answer:?}"
    );
    assert_eq!(
        held_at(&f, &names),
        [Some(root), None, None],
        "the root is at its source"
    );

    // The first rename's call moves the root and then answers an error:
    // the call is uncertain, and the same call again proves the root at
    // the name between before it renames it on, leaving `moves-tmp` empty.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, true);
    let tmp = root_between(&published);
    let names = [ROOT, tmp.as_str(), BESIDE_ROOT];
    let root = make_root(&f);
    let scope = store_root(&f);
    let parked = scope.join(&tmp);
    let renames = AtomicUsize::new(0);
    let moving = move_hooks::observe(move |reached| {
        if reached.scope != scope
            || reached.point != Point::Store(Stage::TreeRename)
            || reached.item != ROOT
            || renames.fetch_add(1, Ordering::SeqCst) != 0
        {
            return Ok(());
        }
        std::fs::rename(scope.join(ROOT), &parked)?;
        Err(std::io::Error::other(
            "a test's rename moved its entry and failed",
        ))
    });
    let answer = published.install_root(&f.workspace);
    drop(moving);
    assert!(
        matches!(answer, Outcome::Unknown(_)),
        "a first rename that moved the root and failed is uncertain: {answer:?}"
    );
    assert_eq!(held_at(&f, &names), [None, Some(root), None]);
    let log = move_hooks::log(&[f.root(), &store_root(&f)]);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "the same call again is done: {answer:?}"
    );
    assert_eq!(
        root_steps(&log),
        vec![
            store(Stage::PlacedLook, &tmp),
            store(Stage::PlacedLook, ROOT),
            store(Stage::PlacedSync, BETWEEN_DIR),
            store(Stage::PlacedSync, ROOT_DIR),
            store(Stage::PlacedEnd, &tmp),
            store(Stage::PlacedEnd, ROOT),
            store(Stage::TreeRename, &tmp),
            (Point::RootInstalled, FILE.to_string()),
        ],
        "the root at the name between is proved there before it is renamed on"
    );
    drop(log);
    assert_eq!(held_at(&f, &names), [None, None, Some(root)]);
    assert_eq!(
        between_left(&f),
        Some(Vec::new()),
        "`moves-tmp` is left empty"
    );

    // Handed a workspace whose move store does not own the move, the call
    // refuses before it reaches anything; the owner's workspace installs.
    let f = fixture();
    let other = fixture();
    let mut published = published_to(&f, BESIDE, false);
    let names = [ROOT, BESIDE_ROOT];
    let root = make_root(&f);
    other.workspace.move_store().unwrap();
    let log = move_hooks::log(&[f.root(), &store_root(&f), other.root(), &store_root(&other)]);
    let answer = published.install_root(&other.workspace);
    assert!(
        matches!(answer, Outcome::NotDone(_)),
        "another workspace's store is refused: {answer:?}"
    );
    assert_eq!(log.entries(), Vec::new(), "nothing is reached");
    drop(log);
    assert_eq!(held_at(&f, &names), [Some(root), None]);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "the owner's workspace installs the root: {answer:?}"
    );
    assert_eq!(held_at(&f, &names), [None, Some(root)]);
}

/// A change of the case of a document's name whose source has no
/// histories, its manifest declaring that the root of its histories goes
/// through a name between, leaves the histories of another document beside
/// the source's name where they are, byte for byte: the name between is
/// the move's own, and no entry beside the root's two names is taken for
/// it.
#[cfg(unix)]
#[test]
fn a_lineage_root_never_takes_a_neighbours_histories() {
    let f = fixture();
    let fed = move_hooks::feed_case_only(f.root(), FILE);
    let mut published = published_to(&f, CASED, true);
    drop(fed);
    let to = "lineage/d/notes/f/A.md";
    let theirs = store_root(&f).join(BESIDE_ROOT);
    std::fs::create_dir_all(&theirs).unwrap();
    std::fs::write(theirs.join("record"), b"their history").unwrap();
    std::fs::write(theirs.join("tail"), b"their tail").unwrap();
    let number = number_at_path(&theirs);
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "a root at no name is done: {answer:?}"
    );
    assert_eq!(
        held_at(&f, &[ROOT, BESIDE_ROOT, to]),
        [None, Some(number), None],
        "the neighbour's histories stay at their name, and the destination's name holds nothing"
    );
    let files: Vec<(String, Vec<u8>)> = names_in(&theirs)
        .into_iter()
        .map(|name| {
            let bytes = std::fs::read(theirs.join(&name)).unwrap_or_default();
            (name, bytes)
        })
        .collect();
    assert_eq!(
        files,
        vec![
            ("record".to_string(), b"their history".to_vec()),
            ("tail".to_string(), b"their tail".to_vec()),
        ],
        "the neighbour's files hold what they held"
    );
}

#[test]
fn a_lineage_root_clears_only_an_empty_tree_from_its_destination() {
    use crate::sidecar_store::stages::Stage;

    // The destination's name holds a tree of empty directories, as the
    // histories of a document once there leave behind: each directory is
    // removed after every directory in it, the directory it was in synced
    // after each removal, and the root is then renamed onto the name, with
    // or without a name between.
    for between in [false, true] {
        let f = fixture();
        let mut published = published_to(&f, BESIDE, between);
        let root = make_root(&f);
        let store = store_root(&f);
        let histories = tree_at(&store.join(ROOT));
        let theirs = store.join(BESIDE_ROOT);
        for dir in ["a/b/c", "a/d", "e"] {
            std::fs::create_dir_all(theirs.join(dir)).unwrap();
        }
        let log = move_hooks::log(&[store.as_path()]);
        let answer = published.install_root(&f.workspace);
        let steps = prune_steps(&log);
        drop(log);
        assert!(
            matches!(answer, Outcome::Done(())),
            "a root renamed onto an emptied tree is done (between: {between}): {answer:?}"
        );
        assert_eq!(
            held_at(&f, &[ROOT, BESIDE_ROOT]),
            [None, Some(root)],
            "the root is at the destination's name (between: {between})"
        );
        assert_eq!(
            tree_at(&theirs),
            histories,
            "and holds its histories byte for byte (between: {between})"
        );
        let removed: Vec<&str> = steps
            .iter()
            .step_by(2)
            .map(|(_, gone)| gone.as_str())
            .collect();
        let paired: Vec<(Point, String)> = removed
            .iter()
            .flat_map(|gone| {
                let parent = gone.rsplit_once('/').map_or("", |(parent, _)| parent);
                [
                    (Point::Store(Stage::PruneRemove), gone.to_string()),
                    (Point::Store(Stage::PruneSync), parent.to_string()),
                ]
            })
            .collect();
        assert_eq!(
            steps, paired,
            "each removal is followed by the sync of the directory it was in (between: {between})"
        );
        let mut once: Vec<String> = removed.iter().map(|gone| gone.to_string()).collect();
        once.sort();
        let tree =
            ["", "/a", "/a/b", "/a/b/c", "/a/d", "/e"].map(|dir| format!("{BESIDE_ROOT}{dir}"));
        assert_eq!(
            once, tree,
            "every directory of the tree is removed once (between: {between})"
        );
        for (at, gone) in removed.iter().enumerate() {
            let under = format!("{gone}/");
            let later = removed[at + 1..]
                .iter()
                .find(|later| later.starts_with(&under));
            assert_eq!(
                later, None,
                "{gone} is removed after every directory in it: {removed:?}"
            );
        }
    }

    // No other name holds the root while the destination's name holds a
    // tree of empty directories: that tree is the root, found in place, and
    // nothing is removed.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, true);
    let store = store_root(&f);
    let theirs = store.join(BESIDE_ROOT);
    for dir in ["a/b", "c"] {
        std::fs::create_dir_all(theirs.join(dir)).unwrap();
    }
    let number = number_at_path(&theirs);
    let before = tree_at(&theirs);
    let log = move_hooks::log(&[store.as_path()]);
    let answer = published.install_root(&f.workspace);
    let steps = prune_steps(&log);
    drop(log);
    assert!(
        matches!(answer, Outcome::Done(())),
        "a tree at the destination's name alone is the root found in place: {answer:?}"
    );
    assert_eq!(steps, Vec::new(), "nothing is removed");
    assert_eq!(
        held_at(&f, &[ROOT, BESIDE_ROOT]),
        [None, Some(number)],
        "the tree is at the destination's name"
    );
    assert_eq!(
        tree_at(&theirs),
        before,
        "every directory of it is still there"
    );

    // The walk goes 128 directories deep below the destination's name and
    // no deeper: a chain of 128 is removed, and one of 129 refuses the
    // root with nothing removed.
    for (depth, cleared) in [(128, true), (129, false)] {
        let f = fixture();
        let mut published = published_to(&f, BESIDE, false);
        let root = make_root(&f);
        let theirs = store_root(&f).join(BESIDE_ROOT);
        std::fs::create_dir_all(theirs.join(vec!["d"; depth].join("/"))).unwrap();
        let number = number_at_path(&theirs);
        let before = tree_at(&theirs);
        let answer = published.install_root(&f.workspace);
        if cleared {
            assert!(
                matches!(answer, Outcome::Done(())),
                "a chain of {depth} empty directories is removed: {answer:?}"
            );
            assert_eq!(held_at(&f, &[ROOT, BESIDE_ROOT]), [None, Some(root)]);
        } else {
            assert!(
                matches!(answer, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
                "a chain of {depth} empty directories refuses the root: {answer:?}"
            );
            assert_eq!(
                held_at(&f, &[ROOT, BESIDE_ROOT]),
                [Some(root), Some(number)],
                "nothing moved past the cap"
            );
            assert_eq!(tree_at(&theirs), before, "nothing is removed past the cap");
        }
    }

    // The walk that only reads takes a tree of 4,096 directories, its top
    // counted, and no more. With 4,095 empty directories side by side in
    // it the walk passes and the first removal is reached, made to fail so
    // that the tree stays whole: 4,096 removals each with a sync are slow,
    // and the smaller trees above pin a whole removal. With 4,096 the root
    // is refused before any removal.
    for (beside, cleared) in [(4_095, true), (4_096, false)] {
        let f = fixture();
        let mut published = published_to(&f, BESIDE, false);
        let root = make_root(&f);
        let store = store_root(&f);
        let theirs = store.join(BESIDE_ROOT);
        std::fs::create_dir_all(&theirs).unwrap();
        for at in 0..beside {
            std::fs::create_dir(theirs.join(format!("d{at}"))).unwrap();
        }
        let number = number_at_path(&theirs);
        let before = tree_at(&theirs);
        let removing = Point::Store(Stage::PruneRemove);
        let failing = cleared.then(|| move_hooks::fail_at(&store, BESIDE_ROOT, removing, 1));
        let log = move_hooks::log(&[store.as_path()]);
        let answer = published.install_root(&f.workspace);
        let steps = prune_steps(&log);
        drop(log);
        drop(failing);
        let removed = steps
            .iter()
            .filter(|(point, _)| *point == Point::Store(Stage::PruneRemove))
            .count();
        let all = beside + 1;
        if cleared {
            assert!(
                matches!(
                    &answer,
                    Outcome::NotDone(ChanError::Io(said))
                        if said.contains("a test failed Store(PruneRemove)")
                ),
                "a tree of {all} empty directories passes the walk to a first removal that fails: {answer:?}"
            );
            assert_eq!(
                (steps.len(), removed, held_at(&f, &[ROOT, BESIDE_ROOT])),
                (1, 1, vec![Some(root), Some(number)]),
                "one removal is reached and fails, and nothing moved ({all} directories)"
            );
            assert_eq!(
                tree_at(&theirs),
                before,
                "every directory is still there after the first removal failed ({all} directories)"
            );
        } else {
            assert!(
                matches!(answer, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
                "a tree of {all} empty directories refuses the root: {answer:?}"
            );
            assert_eq!(
                (removed, held_at(&f, &[ROOT, BESIDE_ROOT])),
                (0, vec![Some(root), Some(number)]),
                "nothing is removed and nothing moved past the cap"
            );
            assert_eq!(
                tree_at(&theirs),
                before,
                "every directory is still there past the cap"
            );
        }
    }

    // A writer's temporary in an otherwise empty tree at the destination's
    // name, which a listing of records would not show: the root is refused
    // and nothing is removed.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, false);
    let root = make_root(&f);
    let store = store_root(&f);
    let theirs = store.join(BESIDE_ROOT);
    std::fs::create_dir_all(theirs.join("x/z")).unwrap();
    std::fs::write(theirs.join("x/.chan-write-new-1a-0000000000000001"), b"").unwrap();
    let number = number_at_path(&theirs);
    let before = tree_at(&theirs);
    let log = move_hooks::log(&[store.as_path()]);
    let answer = published.install_root(&f.workspace);
    let steps = prune_steps(&log);
    drop(log);
    assert!(
        matches!(answer, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
        "a tree that holds a writer's temporary refuses the root: {answer:?}"
    );
    assert_eq!(
        held_at(&f, &[ROOT, BESIDE_ROOT]),
        [Some(root), Some(number)],
        "nothing moved"
    );
    assert_eq!(
        (tree_at(&theirs), steps),
        (before, Vec::new()),
        "nothing is removed from a tree that holds a writer's temporary"
    );

    // The root at the source, an empty directory at its name between and a
    // tree of empty directories at the destination's name: two names hold
    // an entry, and nothing is removed, neither at the name between nor at
    // the destination's.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, true);
    let tmp = root_between(&published);
    let names = [ROOT, tmp.as_str(), BESIDE_ROOT];
    make_root(&f);
    let store = store_root(&f);
    std::fs::create_dir_all(store.join(&tmp)).unwrap();
    std::fs::create_dir_all(store.join(BESIDE_ROOT).join("a")).unwrap();
    let held = held_at(&f, &names);
    let trees = names.map(|name| tree_at(&store.join(name)));
    let log = move_hooks::log(&[store.as_path()]);
    let answer = published.install_root(&f.workspace);
    let steps = (root_steps(&log), prune_steps(&log));
    drop(log);
    assert!(
        matches!(answer, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
        "a root at its source and a directory at its name between are refused: {answer:?}"
    );
    assert_eq!(
        steps,
        (Vec::new(), Vec::new()),
        "no rename, no removal and no install"
    );
    assert_eq!(held_at(&f, &names), held, "every name holds what it held");
    assert_eq!(
        names.map(|name| tree_at(&store.join(name))),
        trees,
        "and every tree is whole"
    );

    // The first removal fails, before anything is removed: the call is not
    // done, the tree is whole and the root at its source. The same call
    // again removes the tree and installs the root.
    let f = fixture();
    let mut published = published_to(&f, BESIDE, false);
    let root = make_root(&f);
    let store = store_root(&f);
    let histories = tree_at(&store.join(ROOT));
    let theirs = store.join(BESIDE_ROOT);
    for dir in ["a/b", "c"] {
        std::fs::create_dir_all(theirs.join(dir)).unwrap();
    }
    let number = number_at_path(&theirs);
    let before = tree_at(&theirs);
    let removing = Point::Store(Stage::PruneRemove);
    let failing = move_hooks::fail_at(&store, BESIDE_ROOT, removing, 1);
    let answer = published.install_root(&f.workspace);
    drop(failing);
    assert!(
        matches!(answer, Outcome::NotDone(_)),
        "a first removal that failed is not done: {answer:?}"
    );
    assert_eq!(
        held_at(&f, &[ROOT, BESIDE_ROOT]),
        [Some(root), Some(number)],
        "the root is at its source after a first removal that failed"
    );
    assert_eq!(
        tree_at(&theirs),
        before,
        "every directory of the tree is still there after a first removal that failed"
    );
    let answer = published.install_root(&f.workspace);
    assert!(
        matches!(answer, Outcome::Done(())),
        "the same call again after a first removal that failed is done: {answer:?}"
    );
    assert_eq!(
        (held_at(&f, &[ROOT, BESIDE_ROOT]), tree_at(&theirs)),
        (vec![None, Some(root)], histories),
        "the root is at the destination's name with its histories byte for byte"
    );

    // A removal is made, and then the sync of the directory it was in, or
    // the next removal, fails: the call is uncertain with the root at its
    // source. The same call again removes what is left of the tree and
    // installs the root.
    for (stage, nth) in [(Stage::PruneSync, 1), (Stage::PruneRemove, 2)] {
        let f = fixture();
        let mut published = published_to(&f, BESIDE, false);
        let root = make_root(&f);
        let store = store_root(&f);
        let histories = tree_at(&store.join(ROOT));
        let theirs = store.join(BESIDE_ROOT);
        for dir in ["a/b", "c"] {
            std::fs::create_dir_all(theirs.join(dir)).unwrap();
        }
        let number = number_at_path(&theirs);
        let before = tree_at(&theirs);
        let failing = move_hooks::fail_at(&store, BESIDE_ROOT, Point::Store(stage), nth);
        let answer = published.install_root(&f.workspace);
        drop(failing);
        assert!(
            matches!(answer, Outcome::Unknown(_)),
            "a {stage:?} that failed after a removal is uncertain: {answer:?}"
        );
        assert_eq!(
            (held_at(&f, &[ROOT, BESIDE_ROOT]), tree_at(&theirs).len()),
            (vec![Some(root), Some(number)], before.len() - 1),
            "one directory of the tree is removed and the root is at its source ({stage:?})"
        );
        let answer = published.install_root(&f.workspace);
        assert!(
            matches!(answer, Outcome::Done(())),
            "the same call again after a {stage:?} that failed is done: {answer:?}"
        );
        assert_eq!(
            (held_at(&f, &[ROOT, BESIDE_ROOT]), tree_at(&theirs)),
            (vec![None, Some(root)], histories),
            "the root is at the destination's name with its histories byte for byte ({stage:?})"
        );
    }
}

/// The bytes of a document's recovery record that records `path` as its
/// own, as the editor spells one.
fn draft_record(path: &str) -> Vec<u8> {
    let path = serde_json::to_string(path).unwrap();
    format!(r#"{{"path":{path},"text":"draft"}}"#).into_bytes()
}

/// The bytes of a document's journal, which a move leaves as they are.
const JOURNAL: &[u8] = b"journal of the draft\n";

/// The digest and the length of `bytes`, as a part records an image.
fn image(bytes: &[u8]) -> ([u8; 32], u64) {
    (Sha256::digest(bytes).into(), bytes.len() as u64)
}

/// The record and the journal of the document at `path`, which a move
/// takes to `new_path`: the record changes the path it records, the
/// journal keeps its bytes.
fn pair(path: &str, new_path: &str) -> Vec<MovedPart> {
    let part = |part, before: &[u8], after: &[u8], old_token| MovedPart {
        path: path.to_string(),
        new_path: new_path.to_string(),
        part,
        before: image(before),
        after: image(after),
        old_token,
    };
    let token = serde_json::to_string(path).unwrap();
    vec![
        part(
            PartKind::Document,
            &draft_record(path),
            &draft_record(new_path),
            Some(token),
        ),
        part(PartKind::Journal, JOURNAL, JOURNAL, None),
    ]
}

/// The store-relative name of the file `part` of the document at `path`.
fn store_name(path: &str, part: PartKind) -> String {
    part_rel(path, part).unwrap()
}

/// Put the record and the journal of the document at `path` in the
/// fixture's store.
fn seed_pair(f: &Fixture, path: &str) {
    let store = store_root(f);
    let parts = [
        (PartKind::Document, draft_record(path)),
        (PartKind::Journal, JOURNAL.to_vec()),
    ];
    for (part, bytes) in parts {
        let file = store.join(store_name(path, part));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }
}

/// The manifest of the fixture's file moved to `new_path` with its record
/// and its journal carried by aliases, the root of its histories through
/// a name between.
fn aliased(new_path: &str) -> MoveManifest {
    let alias = |part| MoveAlias {
        from: store_name(FILE, part),
        to: store_name(new_path, part),
    };
    MoveManifest {
        files: pair(FILE, new_path),
        aliases: vec![alias(PartKind::Journal), alias(PartKind::Document)],
        lineage_tmp: true,
        ..carrying(FILE, new_path, None)
    }
}

/// A version of none for each history `manifest` carries.
fn versions_of(manifest: &MoveManifest) -> std::collections::HashMap<String, Option<u64>> {
    let paths = manifest.lineages.iter();
    paths.map(|lineage| (lineage.path.clone(), None)).collect()
}

/// The fixture's file, or folder, at `from` moved to `to` with `manifest`
/// and published, by the leg `leg`.
#[track_caller]
fn published_by(
    f: &Fixture,
    from: &str,
    to: &str,
    manifest: MoveManifest,
    leg: MoveLeg,
) -> PublishedMove {
    let plan = stable(f, from, to);
    let evidence = plan
        .read_sources(&f.workspace, manifest)
        .unwrap_or_else(|error| panic!("reading the sources of {from}: {error}"));
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("{from} was not sealed: {fault:?}"));
    let (published, steps) = publish(f, sealed);
    assert!(
        moved_by(&published, leg),
        "the move: {}",
        answered(&published)
    );
    let taken = steps
        .iter()
        .filter(|(point, _)| matches!(point, Point::LegTaken(_)));
    assert_eq!(taken.count(), 1, "the move takes one leg");
    published.unwrap_or_else(|fault| panic!("{from} was not published: {fault:?}"))
}

/// Read and install every part of `published` left, each one `Done`.
#[track_caller]
fn install_parts(f: &Fixture, published: &mut PublishedMove) {
    let mut parts = published.verified_parts(&f.workspace);
    while let Some(part) = parts.next_part() {
        let part = part.unwrap_or_else(|error| panic!("a part was not verified: {error}"));
        let path = part.path().to_string();
        let installed = parts.install(part);
        assert!(
            matches!(installed, Outcome::Done(())),
            "the part {path} is installed: {installed:?}"
        );
    }
}

/// Take `published` from its published entry to its done record, every
/// step `Done`, with `versions` for its histories.
#[track_caller]
fn finish(
    f: &Fixture,
    published: &mut PublishedMove,
    versions: &std::collections::HashMap<String, Option<u64>>,
) -> DoneMapping {
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    install_parts(f, published);
    let marked = published.mark_installed(&f.workspace, versions);
    assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
    let removed = published.remove_sources(&f.workspace, 32);
    assert!(
        matches!(removed, Outcome::Done(0)),
        "the sources: {removed:?}"
    );
    match published.commit(&f.workspace) {
        Outcome::Done(mapping) => mapping,
        other => panic!("the move is not committed: {other:?}"),
    }
}

/// Each reach of a store stage among `stages` in `entries`, with its item.
fn stages_in(
    entries: &[(Point, String)],
    stages: &[crate::sidecar_store::stages::Stage],
) -> Vec<(Point, String)> {
    let kept = |point: &Point| matches!(point, Point::Store(stage) if stages.contains(stage));
    let picked = entries.iter().filter(|(point, _)| kept(point));
    picked.cloned().collect()
}

/// The place of the first reach of `point` in `entries`.
fn first_at(entries: &[(Point, String)], point: Point) -> Option<usize> {
    entries.iter().position(|(reached, _)| *reached == point)
}

#[cfg(unix)]
#[test]
fn each_intent_transition_is_synced_before_its_next_effect() {
    use crate::move_hooks::Transition;
    use crate::sidecar_store::stages::Stage;

    // A document with a dirty pair, moved to another folder by links.
    let f = fixture_with_archive(fixture());
    let to = "archive/a.md";
    seed_pair(&f, FILE);
    let manifest = MoveManifest {
        files: pair(FILE, to),
        ..carrying(FILE, to, None)
    };
    let versions = versions_of(&manifest);
    let store = store_root(&f);
    let log = move_hooks::log(&[f.root(), &store]);
    let plan = stable(&f, FILE, to);
    let evidence = plan
        .read_sources(&f.workspace, manifest)
        .unwrap_or_else(|error| panic!("reading the sources of {FILE}: {error}"));
    let sealed = plan.seal(&f.workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("{FILE} was not sealed: {fault:?}"));
    let id = sealed.intent_id().to_string();
    let record = format!("moves/{id}.json");
    let (published, _) = publish_by_links(&f, sealed);
    assert!(
        moved_by(&published, MoveLeg::Link),
        "the move goes by links: {}",
        answered(&published)
    );
    let mut published = published.unwrap_or_else(|fault| panic!("not published: {fault:?}"));
    finish(&f, &mut published, &versions);
    let entries = log.entries();
    drop(log);

    let dispatch: Vec<&Point> = entries
        .iter()
        .map(|(point, _)| point)
        .filter(|point| matches!(point, Point::Classified(_) | Point::LegTaken(_)))
        .collect();
    assert_eq!(
        dispatch,
        vec![
            &Point::Classified(MoveArm::Stable),
            &Point::LegTaken(MoveLeg::Link)
        ],
        "the move is planned once as stable and takes the link leg once"
    );
    let before = |first: Point, then: Point| {
        let (at, next) = (first_at(&entries, first), first_at(&entries, then));
        assert!(
            matches!((at, next), (Some(at), Some(next)) if at < next),
            "{first:?} is reached before {then:?}: {at:?}, {next:?}"
        );
    };
    before(Point::Durable(Transition::Sealed), Point::PlaceholderCreate);
    before(Point::Durable(Transition::Witnessed), Point::ProbeLink);
    before(Point::Durable(Transition::Installed), Point::PairRemove);
    before(
        Point::Durable(Transition::Installed),
        Point::Store(Stage::Unlink),
    );
    before(Point::Durable(Transition::Completed), Point::Finished);
    // On the record's name, each transition is durable only after the
    // write that makes it: the creation's publication, the sync of its
    // directory and its end, then each replacement's rename, the sync of
    // its directory and its end.
    let written = [
        Stage::NewPublish,
        Stage::NewDirSync,
        Stage::NewEnd,
        Stage::SwapRename,
        Stage::SwapDirSync,
        Stage::SwapEnd,
    ];
    let on_name: Vec<Point> = entries
        .iter()
        .filter(|(point, item)| {
            *item == record
                && match point {
                    Point::Durable(_) => true,
                    Point::Store(stage) => written.contains(stage),
                    _ => false,
                }
        })
        .map(|(point, _)| *point)
        .collect();
    let replaced = |transition| {
        vec![
            Point::Store(Stage::SwapRename),
            Point::Store(Stage::SwapDirSync),
            Point::Store(Stage::SwapEnd),
            Point::Durable(transition),
        ]
    };
    assert_eq!(
        on_name,
        [
            vec![
                Point::Store(Stage::NewPublish),
                Point::Store(Stage::NewDirSync),
                Point::Store(Stage::NewEnd),
                Point::Durable(Transition::Sealed),
            ],
            replaced(Transition::Witnessed),
            replaced(Transition::Installed),
            replaced(Transition::Completed),
        ]
        .concat(),
        "each transition is durable after its write's rename or publication, sync and end"
    );
    assert_eq!(
        entries.last().map(|(point, _)| point),
        Some(&Point::Finished),
        "nothing follows the end of the move"
    );
    let span = match (
        first_at(&entries, Point::Durable(Transition::Sealed)),
        first_at(&entries, Point::Durable(Transition::Completed)),
    ) {
        (Some(sealed), Some(completed)) => &entries[sealed..completed],
        other => panic!("the move was sealed and completed: {other:?}"),
    };
    let on_record = stages_in(
        span,
        &[
            Stage::SwapReread,
            Stage::SwapRename,
            Stage::NewPublish,
            Stage::Unlink,
        ],
    );
    let on_record: Vec<_> = on_record
        .into_iter()
        .filter(|(_, item)| *item == record)
        .collect();
    let swap = [
        (Point::Store(Stage::SwapReread), record.clone()),
        (Point::Store(Stage::SwapRename), record.clone()),
    ];
    assert_eq!(
        on_record,
        [swap.clone(), swap.clone(), swap].concat(),
        "the record is replaced over itself three times, never created or unlinked"
    );
    assert_eq!(
        (
            std::fs::read(store.join(store_name(to, PartKind::Document))).ok(),
            std::fs::read(store.join(store_name(to, PartKind::Journal))).ok(),
            names_in(&store.join("v1/documents/notes")),
        ),
        (Some(draft_record(to)), Some(JOURNAL.to_vec()), Vec::new()),
        "the pair is at its new names alone"
    );
    assert_eq!(open_record(&f, &id)["state"], "Done", "the record is done");
}

#[test]
fn a_part_that_matches_neither_hash_is_not_installed() {
    use crate::sidecar_store::stages::Stage;

    // The record at its old name holds bytes of neither of its images.
    let f = fixture();
    seed_pair(&f, FILE);
    let store = store_root(&f);
    let old = store.join(store_name(FILE, PartKind::Document));
    std::fs::write(&old, b"another record").unwrap();
    let manifest = MoveManifest {
        files: pair(FILE, BESIDE),
        ..carrying(FILE, BESIDE, None)
    };
    let versions = versions_of(&manifest);
    let mut published = published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native);
    let id = published.intent().intent_id().to_string();
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");

    let log = move_hooks::log(&[f.root(), &store]);
    let mut parts = published.verified_parts(&f.workspace);
    let journal = parts.next_part();
    let journal = match journal {
        Some(Ok(part)) => parts.install(part),
        other => panic!("the journal is verified: {other:?}"),
    };
    let record = parts.next_part();
    let end = parts.next_part();
    assert!(
        matches!(journal, Outcome::Done(())),
        "the journal is installed: {journal:?}"
    );
    assert!(
        matches!(record, Some(Err(_))),
        "a record of neither image is an error: {record:?}"
    );
    assert!(end.is_none(), "the cursor ends at the error: {end:?}");
    let marked = published.mark_installed(&f.workspace, &versions);
    assert!(
        matches!(marked, Outcome::NotDone(_)),
        "the installed switch waits for every part: {marked:?}"
    );
    let swaps = stages_in(&log.entries(), &[Stage::SwapRename]);
    drop(log);
    assert_eq!(swaps, Vec::new(), "no record is replaced");
    assert_eq!(
        (
            open_record(&f, &id)["installed"].clone(),
            std::fs::read(&old).ok(),
            number_or_none(&store.join(store_name(BESIDE, PartKind::Document))),
        ),
        (
            serde_json::json!(false),
            Some(b"another record".to_vec()),
            None
        ),
        "the record is not installed, and the part is not created at its new name"
    );
}

#[test]
fn source_pairs_go_in_bounded_steps_after_the_installed_switch() {
    use crate::sidecar_store::stages::Stage;

    // A folder of three documents, each with its pair.
    let f = fixture();
    let docs = ["notes/a.md", "notes/b.md", "notes/c.md"];
    for doc in &docs[1..] {
        std::fs::write(f.disk().join(doc), TEXT).unwrap();
    }
    let moved = |doc: &str| doc.replacen("notes", "archive", 1);
    let mut manifest = MoveManifest::default();
    for doc in docs {
        seed_pair(&f, doc);
        let one = carrying(doc, &moved(doc), None);
        manifest.lineages.extend(one.lineages);
        manifest.sources.extend(one.sources);
        manifest.files.extend(pair(doc, &moved(doc)));
    }
    let versions = versions_of(&manifest);
    let mut published = published_by(&f, "notes", "archive", manifest, MoveLeg::Native);
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    install_parts(&f, &mut published);
    let store = store_root(&f);
    let held = |doc: &str| {
        let names = [PartKind::Document, PartKind::Journal];
        names.map(|part| store.join(store_name(doc, part)).exists())
    };

    let log = move_hooks::log(&[f.root(), &store]);
    let early = published.remove_sources(&f.workspace, 1);
    assert!(
        matches!(early, Outcome::NotDone(_)),
        "nothing is removed before the installed switch: {early:?}"
    );
    let reached = log.entries();
    assert!(
        first_at(&reached, Point::PairRemove).is_none(),
        "no source file is looked at: {reached:?}"
    );
    drop(log);
    let marked = published.mark_installed(&f.workspace, &versions);
    assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
    let first = published.remove_sources(&f.workspace, 1);
    assert!(
        matches!(first, Outcome::Done(2)),
        "one key is removed, two are left: {first:?}"
    );
    assert_eq!(
        docs.map(held),
        [[false, false], [true, true], [true, true]],
        "the first key's files are gone and the others kept"
    );
    let early = published.commit(&f.workspace);
    assert!(
        matches!(early, Outcome::NotDone(_)),
        "the move is not completed while source files are left: {early:?}"
    );
    let second = published.remove_sources(&f.workspace, 1);
    let third = published.remove_sources(&f.workspace, 1);
    assert!(
        matches!((&second, &third), (Outcome::Done(1), Outcome::Done(0))),
        "the keys go one a call: {second:?}, {third:?}"
    );
    assert_eq!(
        docs.map(held),
        [[false, false]; 3],
        "every source file is gone"
    );
    let committed = published.commit(&f.workspace);
    assert!(
        matches!(&committed, Outcome::Done(mapping) if mapping.lineages().count() == 3),
        "the move is completed: {committed:?}"
    );

    // The source record overwritten with other bytes after the switch: it
    // is not the file the move took, and stays.
    let f = fixture();
    seed_pair(&f, FILE);
    let manifest = MoveManifest {
        files: pair(FILE, BESIDE),
        ..carrying(FILE, BESIDE, None)
    };
    let versions = versions_of(&manifest);
    let mut published = published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native);
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    install_parts(&f, &mut published);
    let marked = published.mark_installed(&f.workspace, &versions);
    assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
    let store = store_root(&f);
    let old = store_name(FILE, PartKind::Document);
    std::fs::write(store.join(&old), b"a later record").unwrap();
    let log = move_hooks::log(&[f.root(), &store]);
    let removed = published.remove_sources(&f.workspace, 32);
    let unlinked = stages_in(&log.entries(), &[Stage::Unlink]);
    drop(log);
    assert!(
        matches!(removed, Outcome::NotDone(_)),
        "a source record of other bytes is not removed: {removed:?}"
    );
    assert_eq!(unlinked, Vec::new(), "nothing is unlinked");
    assert_eq!(
        std::fs::read(store.join(&old)).ok(),
        Some(b"a later record".to_vec()),
        "the record keeps its bytes"
    );

    // An observer replaces the source journal's name, at its removal, by a
    // second name of the journal at its new name: that name is the new
    // journal's, and is left.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let f = fixture();
        seed_pair(&f, FILE);
        let manifest = MoveManifest {
            files: pair(FILE, BESIDE),
            ..carrying(FILE, BESIDE, None)
        };
        let versions = versions_of(&manifest);
        let mut published = published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native);
        let root = published.install_root(&f.workspace);
        assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
        install_parts(&f, &mut published);
        let marked = published.mark_installed(&f.workspace, &versions);
        assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
        let store = store_root(&f);
        let old = store_name(FILE, PartKind::Journal);
        let (from, to) = (
            store.join(&old),
            store.join(store_name(BESIDE, PartKind::Journal)),
        );
        let linked = std::sync::atomic::AtomicBool::new(false);
        let scope = store.clone();
        let item = old.clone();
        let replacing = move_hooks::observe(move |reached| {
            let ours = reached.scope == scope && reached.item == item;
            if ours && reached.point == Point::PairRemove && !linked.swap(true, Ordering::SeqCst) {
                std::fs::remove_file(&from)?;
                std::fs::hard_link(&to, &from)?;
            }
            Ok(())
        });
        let log = move_hooks::log(&[f.root(), &store]);
        let removed = published.remove_sources(&f.workspace, 32);
        let unlinked = stages_in(&log.entries(), &[Stage::Unlink]);
        drop(log);
        drop(replacing);
        assert!(
            matches!(removed, Outcome::Done(0)),
            "the pair is done with: {removed:?}"
        );
        let journal: Vec<_> = unlinked.iter().filter(|(_, at)| *at == old).collect();
        assert_eq!(
            journal,
            Vec::<&(Point, String)>::new(),
            "nothing is unlinked at {old}"
        );
        let links = std::fs::metadata(store.join(store_name(BESIDE, PartKind::Journal)))
            .map(|meta| meta.nlink())
            .ok();
        assert_eq!(links, Some(2), "the new journal keeps both its names");
    }

    // A failure at the second key after the first key's files were removed
    // in the same call: the call is uncertain, and the same call again
    // goes on from the second key and removes every file left.
    let f = fixture();
    let docs = ["notes/a.md", "notes/b.md", "notes/c.md"];
    for doc in &docs[1..] {
        std::fs::write(f.disk().join(doc), TEXT).unwrap();
    }
    let mut manifest = MoveManifest::default();
    for doc in docs {
        seed_pair(&f, doc);
        let one = carrying(doc, &moved(doc), None);
        manifest.lineages.extend(one.lineages);
        manifest.sources.extend(one.sources);
        manifest.files.extend(pair(doc, &moved(doc)));
    }
    let versions = versions_of(&manifest);
    let mut published = published_by(&f, "notes", "archive", manifest, MoveLeg::Native);
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    install_parts(&f, &mut published);
    let marked = published.mark_installed(&f.workspace, &versions);
    assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
    let store = store_root(&f);
    let held = |doc: &str| {
        let names = [PartKind::Document, PartKind::Journal];
        names.map(|part| store.join(store_name(doc, part)).exists())
    };
    let second = store_name(docs[1], PartKind::Document);
    let failing = move_hooks::fail_at(&store, &second, Point::PairRemove, 1);
    let first = published.remove_sources(&f.workspace, 32);
    drop(failing);
    assert!(
        matches!(first, Outcome::Unknown(_)),
        "a file not removed after another was is uncertain: {first:?}"
    );
    assert_eq!(
        docs.map(held),
        [[false, false], [true, true], [true, true]],
        "the first key's files are gone and the others kept"
    );
    let log = move_hooks::log(&[f.root(), &store]);
    let again = published.remove_sources(&f.workspace, 32);
    let looked: Vec<String> = log
        .entries()
        .into_iter()
        .filter(|(point, _)| *point == Point::PairRemove)
        .map(|(_, item)| item)
        .collect();
    drop(log);
    assert!(
        matches!(again, Outcome::Done(0)),
        "the same call again removes every key left: {again:?}"
    );
    assert_eq!(
        looked,
        [docs[1], docs[2]]
            .iter()
            .flat_map(|doc| [
                store_name(doc, PartKind::Document),
                store_name(doc, PartKind::Journal)
            ])
            .collect::<Vec<_>>(),
        "it goes on from the key it stopped at"
    );
    assert_eq!(
        docs.map(held),
        [[false, false]; 3],
        "every source file is gone"
    );

    // The done record's sync failing once: the completion is uncertain,
    // and the same call again proves the same done record, with the same
    // completion time, and answers its mapping.
    let f = fixture();
    seed_pair(&f, FILE);
    let manifest = MoveManifest {
        files: pair(FILE, BESIDE),
        ..carrying(FILE, BESIDE, None)
    };
    let versions = versions_of(&manifest);
    let mut published = published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native);
    let id = published.intent().intent_id().to_string();
    let record = format!("moves/{id}.json");
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    install_parts(&f, &mut published);
    let marked = published.mark_installed(&f.workspace, &versions);
    assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
    let removed = published.remove_sources(&f.workspace, 32);
    assert!(
        matches!(removed, Outcome::Done(0)),
        "the sources: {removed:?}"
    );
    let store = store_root(&f);
    let completed_at = |f: &Fixture| {
        let record = open_record(f, &id);
        let at = record["completed_at"].as_str().map(str::to_string);
        (record["state"].clone(), at)
    };
    let failing = move_hooks::fail_at(&store, &record, Point::Store(Stage::SwapDirSync), 1);
    let first = published.commit(&f.workspace);
    drop(failing);
    let written = completed_at(&f);
    assert!(
        matches!(first, Outcome::Unknown(_)),
        "a done record whose sync failed is uncertain: {first:?}"
    );
    assert!(
        written.0 == "Done" && written.1.is_some(),
        "the done record is at its name: {written:?}"
    );
    let again = published.commit(&f.workspace);
    let log = move_hooks::log(&[f.root(), &store]);
    let third = published.commit(&f.workspace);
    let swaps = stages_in(&log.entries(), &[Stage::SwapRename]);
    drop(log);
    let at = |answer: &Outcome<DoneMapping>| match answer {
        Outcome::Done(mapping) => Some(mapping.completed_at().to_string()),
        _ => None,
    };
    assert_eq!(
        (at(&again), completed_at(&f)),
        (written.1.clone(), written.clone()),
        "the same call again answers the done record written, its completion time kept"
    );
    assert_eq!(
        (again.into_result().ok(), swaps),
        (third.into_result().ok(), Vec::new()),
        "a completed move answers the same mapping again with nothing written"
    );

    // On a volume that holds two spellings of a name as one entry, with the
    // store on it: a source record stored under another spelling of its
    // name, which no alias carries, is read and removed through that
    // spelling when its document moves to another folder, and nothing is
    // left in the source's folder of the store.
    let test = "source_pairs_go_in_bounded_steps_after_the_installed_switch";
    if let Some(base) = crate::workspace::casefold_test_dir(test) {
        let f = fixture_with_archive(fixture_homed_under(&base));
        seed_pair(&f, FILE);
        let to = "archive/a.md";
        let store = store_root(&f);
        let listed = store_name(FILE, PartKind::Document);
        std::fs::remove_file(store.join(&listed)).unwrap();
        let stored = store.join(store_name(CASED, PartKind::Document));
        std::fs::write(&stored, draft_record(FILE)).unwrap();
        let sidecar = f.workspace.editor_sessions().unwrap();
        assert!(
            matches!(sidecar.spelled(&listed), Ok(Spelled::Folded { .. })),
            "the record's own spelling answers for the one it is stored under"
        );
        let manifest = MoveManifest {
            files: pair(FILE, to),
            ..carrying(FILE, to, None)
        };
        let versions = versions_of(&manifest);
        let mut published = published_by(&f, FILE, to, manifest, MoveLeg::Native);
        finish(&f, &mut published, &versions);
        assert_eq!(
            names_in(&store.join("v1/documents/notes")),
            Vec::<String>::new(),
            "no source file is left in the source's folder of the store"
        );
        assert_eq!(
            std::fs::read(store.join(store_name(to, PartKind::Document))).ok(),
            Some(draft_record(to)),
            "the record is at its new name"
        );
    }
}

#[test]
fn the_installed_switch_takes_its_versions_as_given() {
    use crate::sidecar_store::stages::Stage;

    // A folder of two documents with their histories.
    let f = fixture();
    std::fs::write(f.disk().join("notes/b.md"), TEXT).unwrap();
    let docs = ["notes/a.md", "notes/b.md"];
    let mut manifest = MoveManifest::default();
    for doc in docs {
        let one = carrying(doc, &doc.replacen("notes", "archive", 1), None);
        manifest.lineages.extend(one.lineages);
        manifest.sources.extend(one.sources);
    }
    let mut published = published_by(&f, "notes", "archive", manifest, MoveLeg::Native);
    let id = published.intent().intent_id().to_string();
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    install_parts(&f, &mut published);
    let store = store_root(&f);

    let log = move_hooks::log(&[f.root(), &store]);
    let short = std::collections::HashMap::from([(docs[0].to_string(), None)]);
    let marked = published.mark_installed(&f.workspace, &short);
    let swaps = stages_in(&log.entries(), &[Stage::SwapRename]);
    drop(log);
    assert!(
        matches!(marked, Outcome::NotDone(_)),
        "a history with no version given refuses the switch: {marked:?}"
    );
    assert_eq!(swaps, Vec::new(), "no record is replaced");

    let versions = std::collections::HashMap::from([
        (docs[0].to_string(), None),
        (docs[1].to_string(), Some(7)),
    ]);
    let related: Vec<(String, Relation)> = docs
        .iter()
        .map(|doc| (doc.to_string(), Relation::Same))
        .collect();
    let marked = published.mark_installed(&f.workspace, &versions);
    assert_eq!(
        marked.into_result().ok(),
        Some(related.clone()),
        "the switch answers each represented file as the same file"
    );
    let record = open_record(&f, &id);
    let landed = |at: usize| record["moved_lineages"][at]["landed"].clone();
    let sealed = |at: usize| {
        let source = &record["sources"][at];
        (
            source["id"].clone(),
            source["len"].clone(),
            source["sha256"].clone(),
        )
    };
    assert_eq!(
        (0..2)
            .map(|at| {
                let landed = landed(at);
                (
                    landed["version"].clone(),
                    (
                        landed["id"].clone(),
                        landed["len"].clone(),
                        landed["sha256"].clone(),
                    ),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (serde_json::Value::Null, sealed(0)),
            (serde_json::json!("7"), sealed(1)),
        ],
        "each history landed as its sealed file, with its version as given"
    );

    // Asked again, the switch answers the same and writes nothing.
    let log = move_hooks::log(&[f.root(), &store]);
    let again = published.mark_installed(&f.workspace, &versions);
    let swaps = stages_in(&log.entries(), &[Stage::SwapRename]);
    drop(log);
    assert_eq!(
        (again.into_result().ok(), swaps),
        (Some(related), Vec::new()),
        "a switch made answers its relations again with nothing written"
    );

    // A represented file grown past a look's bound at its destination is
    // observed and not read: it is related as contradicted, never an
    // error, and the switch answers it so.
    let f = fixture();
    std::fs::write(f.disk().join("notes/b.md"), TEXT).unwrap();
    let mut manifest = MoveManifest::default();
    for doc in docs {
        let one = carrying(doc, &doc.replacen("notes", "archive", 1), None);
        manifest.lineages.extend(one.lineages);
        manifest.sources.extend(one.sources);
    }
    let versions = versions_of(&manifest);
    let mut published = published_by(&f, "notes", "archive", manifest, MoveLeg::Native);
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    let grown = std::fs::OpenOptions::new()
        .write(true)
        .open(f.disk().join("archive/a.md"))
        .unwrap();
    grown
        .set_len(crate::workspace::RECOVERY_RECORD_LIMIT + 1)
        .unwrap();
    drop(grown);
    let mut failed = Vec::new();
    let mut parts = published.verified_parts(&f.workspace);
    while let Some(next) = parts.next_part() {
        match next {
            Ok(part) => {
                let path = part.path().to_string();
                let installed = parts.install(part);
                if !matches!(installed, Outcome::Done(())) {
                    failed.push(format!("{path}: {installed:?}"));
                    break;
                }
            }
            Err(error) => failed.push(error.to_string()),
        }
    }
    assert_eq!(
        failed,
        Vec::<String>::new(),
        "every part is verified and installed, the file past the bound included"
    );
    let marked = published.mark_installed(&f.workspace, &versions);
    assert_eq!(
        marked.into_result().ok(),
        Some(vec![
            (docs[0].to_string(), Relation::Contradicted),
            (docs[1].to_string(), Relation::Same),
        ]),
        "the file past the bound is contradicted, the other is the same file"
    );
}

/// The fixture with its tree and its library's home, and so its editor
/// store, in directories of their own under `base`.
fn fixture_homed_under(base: &Path) -> Fixture {
    let dir = tempfile::TempDir::new_in(base).unwrap();
    fixture_with_config(dir, tempfile::TempDir::new_in(base).unwrap(), true)
}

#[test]
fn an_aliased_part_is_carried_by_its_leg_and_replaced_where_it_stands() {
    use crate::sidecar_store::stages::Stage;

    let journal = (
        store_name(FILE, PartKind::Journal),
        store_name(BESIDE, PartKind::Journal),
    );
    let record = (
        store_name(FILE, PartKind::Document),
        store_name(BESIDE, PartKind::Document),
    );
    let between = |published: &PublishedMove, k: usize| {
        format!("{BETWEEN_DIR}/{}-a{k}", published.intent().intent_id())
    };

    // A document renamed in its folder, its record and journal each carried
    // by an alias through a name between.
    let f = fixture();
    seed_pair(&f, FILE);
    let manifest = aliased(BESIDE);
    let versions = versions_of(&manifest);
    let mut published = published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native);
    let tmps = [between(&published, 0), between(&published, 1)];
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    let store = store_root(&f);
    let log = move_hooks::log(&[f.root(), &store]);
    install_parts(&f, &mut published);
    let reached = log.entries();
    drop(log);
    let renames = stages_in(&reached, &[Stage::TreeRename]);
    let renamed = |item: &str| (Point::Store(Stage::TreeRename), item.to_string());
    assert_eq!(
        renames,
        vec![
            renamed(&journal.0),
            renamed(&tmps[0]),
            renamed(&record.0),
            renamed(&tmps[1]),
        ],
        "each alias goes through its name between in two renames"
    );
    let on = |item: &str, stages: &[Stage]| {
        let found = stages_in(&reached, stages).into_iter();
        let found = found.filter(|(_, at)| at == item);
        found.map(|(point, _)| point).collect::<Vec<_>>()
    };
    assert_eq!(
        (
            on(&journal.1, &[Stage::ProveRead, Stage::NewPublish]),
            std::fs::read(store.join(&journal.1)).ok(),
        ),
        (vec![Point::Store(Stage::ProveRead)], Some(JOURNAL.to_vec())),
        "the journal is proved where its alias took it, never created"
    );
    assert_eq!(
        (
            on(
                &record.1,
                &[
                    Stage::SwapReread,
                    Stage::SwapRename,
                    Stage::NewPublish,
                    Stage::Unlink
                ]
            ),
            std::fs::read(store.join(&record.1)).ok(),
        ),
        (
            vec![
                Point::Store(Stage::SwapReread),
                Point::Store(Stage::SwapRename)
            ],
            Some(draft_record(BESIDE))
        ),
        "the record is replaced where its alias took it, never created or unlinked"
    );
    let marked = published.mark_installed(&f.workspace, &versions);
    assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
    let log = move_hooks::log(&[f.root(), &store]);
    let removed = published.remove_sources(&f.workspace, 32);
    let unlinked = stages_in(&log.entries(), &[Stage::Unlink]);
    drop(log);
    assert_eq!(
        (removed.into_result().ok(), unlinked),
        (Some(0), Vec::new()),
        "the sources are gone with their aliases, nothing unlinked"
    );
    let committed = published.commit(&f.workspace);
    assert!(
        matches!(committed, Outcome::Done(_)),
        "the move is completed: {committed:?}"
    );
    assert_eq!(
        between_left(&f),
        Some(Vec::new()),
        "`moves-tmp` is left empty"
    );

    // An error at an alias's second rename leaves the journal at its name
    // between; the same install again finishes it.
    let f = fixture();
    seed_pair(&f, FILE);
    let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
    let tmp = between(&published, 0);
    let names = [journal.0.as_str(), tmp.as_str(), journal.1.as_str()];
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    let store = store_root(&f);
    let number = number_or_none(&store.join(&journal.0));
    let mut parts = published.verified_parts(&f.workspace);
    let first = parts.next_part();
    let failing = move_hooks::fail_at(&store, &tmp, Point::Store(Stage::TreeRename), 1);
    let installed = match first {
        Some(Ok(part)) => parts.install(part),
        other => panic!("the alias is verified: {other:?}"),
    };
    drop(failing);
    assert!(
        matches!(installed, Outcome::Unknown(_)),
        "a second rename not made is uncertain: {installed:?}"
    );
    assert_eq!(
        held_at(&f, &names),
        [None, number, None],
        "the journal waits at its name between"
    );
    let mut parts = published.verified_parts(&f.workspace);
    let again = match parts.next_part() {
        Some(Ok(part)) if part.path() == journal.0 => parts.install(part),
        other => panic!("the alias is verified again: {other:?}"),
    };
    assert!(
        matches!(again, Outcome::Done(())),
        "the alias at its name between is taken on: {again:?}"
    );
    assert_eq!(
        held_at(&f, &names),
        [None, None, number],
        "the journal is at its new name"
    );

    // With the barrier of the name between failing, the alias stays there
    // and the part under it is not read.
    let f = fixture();
    seed_pair(&f, FILE);
    let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
    let tmp = between(&published, 0);
    let names = [journal.0.as_str(), tmp.as_str(), journal.1.as_str()];
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    let store = store_root(&f);
    let number = number_or_none(&store.join(&journal.0));
    let left = move_hooks::fail_at(&store, &tmp, Point::Store(Stage::TreeRename), 1);
    let mut parts = published.verified_parts(&f.workspace);
    let first = match parts.next_part() {
        Some(Ok(part)) => parts.install(part),
        other => panic!("the alias is verified: {other:?}"),
    };
    drop(left);
    assert!(
        matches!(first, Outcome::Unknown(_)),
        "left between: {first:?}"
    );
    let failing = move_hooks::fail_at(&store, BETWEEN_DIR, Point::Store(Stage::PlacedSync), 1);
    let mut parts = published.verified_parts(&f.workspace);
    let installed = match parts.next_part() {
        Some(Ok(part)) => parts.install(part),
        other => panic!("the alias is verified: {other:?}"),
    };
    drop(failing);
    let next = parts.next_part();
    assert!(
        matches!(installed, Outcome::Unknown(_)),
        "the alias whose barrier failed is uncertain: {installed:?}"
    );
    assert_eq!(
        held_at(&f, &names),
        [None, number, None],
        "the journal stays between"
    );
    assert!(
        matches!(&next, Some(Ok(part)) if part.path() == journal.0 && part.kind().is_none()),
        "the cursor answers the alias again, and reads no part under it: {next:?}"
    );

    // A record found holding its image after the move, after an error at
    // the sync of its directory, is proved there.
    let f = fixture();
    seed_pair(&f, FILE);
    let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    let store = store_root(&f);
    let dir = "v1/documents/notes";
    let swap = move_hooks::fail_at(&store, &record.1, Point::Store(Stage::SwapDirSync), 1);
    let mut installs = Vec::new();
    let mut parts = published.verified_parts(&f.workspace);
    while let Some(Ok(part)) = parts.next_part() {
        let installed = parts.install(part);
        let done = matches!(installed, Outcome::Done(()));
        installs.push(installed);
        if !done {
            break;
        }
    }
    drop(swap);
    assert!(
        matches!(installs.last(), Some(Outcome::Unknown(_))) && installs.len() == 4,
        "the record's install is uncertain after its replacement: {installs:?}"
    );
    assert_eq!(
        std::fs::read(store.join(&record.1)).ok(),
        Some(draft_record(BESIDE)),
        "the record holds its image after the move"
    );
    for (failing, expected) in [(true, false), (false, true)] {
        let proving =
            failing.then(|| move_hooks::fail_at(&store, dir, Point::Store(Stage::ProveDirSync), 1));
        let mut parts = published.verified_parts(&f.workspace);
        let installed = match parts.next_part() {
            Some(Ok(part)) if part.path() == FILE => parts.install(part),
            other => panic!("the record is verified: {other:?}"),
        };
        drop(proving);
        assert_eq!(
            matches!(installed, Outcome::Done(())),
            expected,
            "the record found in place, its barrier failing: {failing}: {installed:?}"
        );
    }

    // An alias declared from a neighbour's record: the entry at its name
    // before the move is not the record the move carries, and is never
    // renamed.
    let f = fixture();
    seed_pair(&f, FILE);
    let theirs = store_name("notes/c.md", PartKind::Document);
    let store = store_root(&f);
    std::fs::write(store.join(&theirs), draft_record("notes/c.md")).unwrap();
    let manifest = MoveManifest {
        files: pair(FILE, BESIDE),
        aliases: vec![MoveAlias {
            from: theirs.clone(),
            to: record.1.clone(),
        }],
        ..carrying(FILE, BESIDE, None)
    };
    let mut published = published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native);
    let root = published.install_root(&f.workspace);
    assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
    let neighbour = number_or_none(&store.join(&theirs));
    let log = move_hooks::log(&[f.root(), &store]);
    let mut parts = published.verified_parts(&f.workspace);
    let first = parts.next_part();
    let renames = stages_in(&log.entries(), &[Stage::TreeRename]);
    drop(log);
    assert!(
        matches!(first, Some(Err(_))),
        "an alias from another entry than the carried record is refused: {first:?}"
    );
    assert_eq!(
        (renames, held_at(&f, &[theirs.as_str(), record.1.as_str()])),
        (Vec::new(), vec![neighbour, None]),
        "the neighbour's record stays at its name"
    );

    // Two names of one file that no alias declares: nothing is installed.
    #[cfg(unix)]
    {
        let f = fixture();
        seed_pair(&f, FILE);
        let manifest = MoveManifest {
            files: pair(FILE, BESIDE),
            ..carrying(FILE, BESIDE, None)
        };
        let mut published = published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native);
        let root = published.install_root(&f.workspace);
        assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
        let store = store_root(&f);
        std::fs::hard_link(store.join(&journal.0), store.join(&journal.1)).unwrap();
        let log = move_hooks::log(&[f.root(), &store]);
        let mut parts = published.verified_parts(&f.workspace);
        let first = parts.next_part();
        let written = stages_in(&log.entries(), &[Stage::NewPublish, Stage::ProveRead]);
        drop(log);
        assert!(
            matches!(first, Some(Err(_))),
            "two names of one file no alias declares: {first:?}"
        );
        assert_eq!(written, Vec::new(), "nothing is installed");
    }

    // The alias's two names already one file while its name between holds
    // nothing: no rename's step, so nothing is moved or unlinked.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let f = fixture();
        seed_pair(&f, FILE);
        let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
        let tmp = between(&published, 0);
        let root = published.install_root(&f.workspace);
        assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
        let store = store_root(&f);
        std::fs::hard_link(store.join(&journal.0), store.join(&journal.1)).unwrap();
        let log = move_hooks::log(&[f.root(), &store]);
        let mut parts = published.verified_parts(&f.workspace);
        let installed = match parts.next_part() {
            Some(Ok(part)) => parts.install(part),
            other => panic!("the alias is verified: {other:?}"),
        };
        let changed = stages_in(&log.entries(), &[Stage::Unlink, Stage::TreeRename]);
        drop(log);
        assert!(
            matches!(&installed, Outcome::NotDone(ChanError::PathAlreadyExists(name)) if *name == journal.1),
            "two names of one file are refused: {installed:?}"
        );
        assert_eq!(changed, Vec::new(), "nothing is renamed or unlinked");
        let links = std::fs::metadata(store.join(&journal.0))
            .map(|meta| meta.nlink())
            .ok();
        assert_eq!(
            (links, number_or_none(&store.join(&tmp))),
            (Some(2), None),
            "the file keeps both names, and nothing is between"
        );
    }

    // A link to the name between made and the name before not unlinked, as
    // a rename by a link and an unlink leaves it after a kill: the name
    // before is unlinked while it holds that file, and the alias goes on
    // from its name between.
    #[cfg(unix)]
    {
        let f = fixture();
        seed_pair(&f, FILE);
        let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
        let tmp = between(&published, 0);
        let names = [journal.0.as_str(), tmp.as_str(), journal.1.as_str()];
        let root = published.install_root(&f.workspace);
        assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
        let store = store_root(&f);
        let number = number_or_none(&store.join(&journal.0));
        std::fs::create_dir_all(store.join(BETWEEN_DIR)).unwrap();
        std::fs::hard_link(store.join(&journal.0), store.join(&tmp)).unwrap();
        let log = move_hooks::log(&[f.root(), &store]);
        let mut parts = published.verified_parts(&f.workspace);
        let installed = match parts.next_part() {
            Some(Ok(part)) => parts.install(part),
            other => panic!("the alias is verified: {other:?}"),
        };
        let steps = stages_in(
            &log.entries(),
            &[Stage::Unlink, Stage::PlacedSync, Stage::TreeRename],
        );
        drop(log);
        assert!(
            matches!(installed, Outcome::Done(())),
            "the alias's half-made rename is finished: {installed:?}"
        );
        let step = |stage: Stage, item: &str| (Point::Store(stage), item.to_string());
        assert_eq!(
            steps,
            vec![
                step(Stage::Unlink, &journal.0),
                step(Stage::PlacedSync, BETWEEN_DIR),
                step(Stage::PlacedSync, "v1/documents/notes"),
                step(Stage::TreeRename, &tmp),
            ],
            "the name before goes, both directories are synced, then the second rename"
        );
        assert_eq!(
            held_at(&f, &names),
            [None, None, number],
            "the journal is at its new name"
        );
    }

    // The same half-made rename with a step after the unlink of the name
    // before failing, the proof of the name between or the second rename:
    // the name before is gone, so the install is uncertain, and the same
    // install again finishes the alias.
    #[cfg(unix)]
    {
        for failed in [Stage::PlacedLook, Stage::TreeRename] {
            let f = fixture();
            seed_pair(&f, FILE);
            let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
            let tmp = between(&published, 0);
            let names = [journal.0.as_str(), tmp.as_str(), journal.1.as_str()];
            let root = published.install_root(&f.workspace);
            assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
            let store = store_root(&f);
            let number = number_or_none(&store.join(&journal.0));
            std::fs::create_dir_all(store.join(BETWEEN_DIR)).unwrap();
            std::fs::hard_link(store.join(&journal.0), store.join(&tmp)).unwrap();
            let failing = move_hooks::fail_at(&store, &tmp, Point::Store(failed), 1);
            let mut parts = published.verified_parts(&f.workspace);
            let installed = match parts.next_part() {
                Some(Ok(part)) => parts.install(part),
                other => panic!("the alias is verified: {other:?}"),
            };
            drop(failing);
            assert!(
                matches!(installed, Outcome::Unknown(_)),
                "a step after the unlink of the name before is uncertain ({failed:?}): \
                 {installed:?}"
            );
            assert_eq!(
                held_at(&f, &names),
                [None, number, None],
                "the journal waits at its name between alone ({failed:?})"
            );
            let mut parts = published.verified_parts(&f.workspace);
            let again = match parts.next_part() {
                Some(Ok(part)) if part.path() == journal.0 => parts.install(part),
                other => panic!("the alias is verified again: {other:?}"),
            };
            assert!(
                matches!(again, Outcome::Done(())),
                "the same install finishes the alias ({failed:?}): {again:?}"
            );
            assert_eq!(
                held_at(&f, &names),
                [None, None, number],
                "the journal is at its new name ({failed:?})"
            );
        }
    }

    // A link to the new name made from the name between and the name
    // between not unlinked, the name before holding nothing: the name
    // between is unlinked while it holds that file, and the alias is
    // proved at its new name with no rename.
    #[cfg(unix)]
    {
        let f = fixture();
        seed_pair(&f, FILE);
        let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
        let tmp = between(&published, 0);
        let names = [journal.0.as_str(), tmp.as_str(), journal.1.as_str()];
        let root = published.install_root(&f.workspace);
        assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
        let store = store_root(&f);
        let number = number_or_none(&store.join(&journal.0));
        std::fs::create_dir_all(store.join(BETWEEN_DIR)).unwrap();
        std::fs::hard_link(store.join(&journal.0), store.join(&tmp)).unwrap();
        std::fs::rename(store.join(&journal.0), store.join(&journal.1)).unwrap();
        let log = move_hooks::log(&[f.root(), &store]);
        let mut parts = published.verified_parts(&f.workspace);
        let installed = match parts.next_part() {
            Some(Ok(part)) => parts.install(part),
            other => panic!("the alias is verified: {other:?}"),
        };
        let steps = stages_in(
            &log.entries(),
            &[Stage::Unlink, Stage::PlacedSync, Stage::TreeRename],
        );
        drop(log);
        assert!(
            matches!(installed, Outcome::Done(())),
            "the alias's half-made second rename is finished: {installed:?}"
        );
        let step = |stage: Stage, item: &str| (Point::Store(stage), item.to_string());
        assert_eq!(
            steps,
            vec![
                step(Stage::Unlink, &tmp),
                step(Stage::PlacedSync, "v1/documents/notes"),
                step(Stage::PlacedSync, BETWEEN_DIR),
            ],
            "the name between goes, and both directories are synced with no rename"
        );
        assert_eq!(
            held_at(&f, &names),
            [None, None, number],
            "the journal is at its new name alone"
        );
    }

    // On Windows a file held open by a handle that does not share its
    // deletion, as a caller's own handle under an alias may be, is not
    // renamed: the caller closes it first. Closed, the same install
    // renames it.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        let f = fixture();
        seed_pair(&f, FILE);
        let mut published = published_by(&f, FILE, BESIDE, aliased(BESIDE), MoveLeg::Native);
        let root = published.install_root(&f.workspace);
        assert!(matches!(root, Outcome::Done(())), "the root: {root:?}");
        let store = store_root(&f);
        // FILE_SHARE_READ | FILE_SHARE_WRITE, no FILE_SHARE_DELETE.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(store.join(&journal.0))
            .unwrap();
        let mut parts = published.verified_parts(&f.workspace);
        let installed = match parts.next_part() {
            Some(Ok(part)) => parts.install(part),
            other => panic!("the alias is verified: {other:?}"),
        };
        assert!(
            !matches!(installed, Outcome::Done(())),
            "a file held open is not renamed: {installed:?}"
        );
        drop(held);
        let mut parts = published.verified_parts(&f.workspace);
        let installed = match parts.next_part() {
            Some(Ok(part)) => parts.install(part),
            other => panic!("the alias is verified: {other:?}"),
        };
        assert!(
            matches!(installed, Outcome::Done(())),
            "closed, it is renamed: {installed:?}"
        );
    }

    // On a volume that holds two spellings of a name as one entry, with the
    // store on it: a change of the name's case.
    let test = "an_aliased_part_is_carried_by_its_leg_and_replaced_where_it_stands";
    if let Some(base) = crate::workspace::casefold_test_dir(test) {
        let f = fixture_homed_under(&base);
        seed_pair(&f, FILE);
        let sidecar = f.workspace.editor_sessions().unwrap();
        let cased = (
            store_name(CASED, PartKind::Document),
            store_name(CASED, PartKind::Journal),
        );
        let number = match sidecar.spelled(&record.0) {
            Ok(Spelled::Listed { number, .. }) => Some(number),
            _ => None,
        };
        assert!(number.is_some(), "the record is listed at its old spelling");
        assert_eq!(
            sidecar.spelled(&cased.0).ok(),
            number.map(|number| Spelled::Folded { number }),
            "the new spelling answers for the old"
        );
        let manifest = aliased(CASED);
        let versions = versions_of(&manifest);
        let mut published = {
            let _fed = move_hooks::feed_case_only(f.root(), FILE);
            published_by(&f, FILE, CASED, manifest, MoveLeg::CaseOnly)
        };
        let store = store_root(&f);
        let log = move_hooks::log(&[f.root(), &store]);
        finish(&f, &mut published, &versions);
        let unlinked = stages_in(&log.entries(), &[Stage::Unlink]);
        drop(log);
        assert_eq!(unlinked, Vec::new(), "nothing is unlinked");
        let number = match sidecar.spelled(&cased.0) {
            Ok(Spelled::Listed { number, .. }) => Some(number),
            _ => None,
        };
        assert!(number.is_some(), "the record is listed at its new spelling");
        assert_eq!(
            sidecar.spelled(&record.0).ok(),
            number.map(|number| Spelled::Folded { number }),
            "the old spelling answers for the new"
        );
        assert_eq!(
            names_in(&store.join("v1/documents/notes")),
            vec!["A.md.journal".to_string(), "A.md.json".to_string()],
            "the pair is listed under its new spelling alone"
        );
    }
}

const LEGACY: &[u8] = br#"{"path":"notes\/a.md","text":"draft"}"#;

fn legacy_manifest(carried: bool) -> MoveManifest {
    let mut manifest = aliased(BESIDE);
    if !carried {
        manifest.aliases.clear();
    }
    manifest.sources[0].state = SourceState::Dirty;
    manifest.files[0].before = image(LEGACY);
    manifest.files[0].old_token = Some(r#""notes\/a.md""#.to_string());
    manifest
}

fn mixed_folder() -> MoveManifest {
    let mut manifest = MoveManifest::default();
    for (path, state) in [
        (FILE, SourceState::Dirty),
        ("notes/b.md", SourceState::Clean),
        ("notes/c.md", SourceState::Conflicted),
        ("notes/d.excalidraw", SourceState::Dirty),
    ] {
        let new = path.replacen("notes", "archive", 1);
        let mut one = carrying(path, &new, None);
        one.sources[0].state = state;
        if path.ends_with(".excalidraw") {
            one.sources[0].kind = SourceKind::Drawing;
            let mut scene = pair(path, &new).remove(0);
            scene.part = PartKind::Scene;
            manifest.files.push(scene);
        } else {
            manifest.lineages.extend(one.lineages);
            if state != SourceState::Clean {
                manifest.files.extend(pair(path, &new));
            }
        }
        manifest.sources.extend(one.sources);
    }
    manifest
}

fn verify_move(workspace: &Workspace, published: &mut PublishedMove) -> Result<()> {
    published.install_root(workspace).into_result()?;
    let mut parts = published.verified_parts(workspace);
    while let Some(next) = parts.next_part() {
        parts.install(next?).into_result()?;
    }
    Ok(())
}

fn editor_move_child(child: Child) -> ! {
    let library = Library::open_at(child.config().to_path_buf()).unwrap();
    let workspace = open(&library, child.root());
    let _volume = move_hooks::volume(workspace.root());
    let _armed = child.arm(&workspace);
    let (from, to, manifest) = match child.scenario() {
        "reverse" => {
            workspace.replay_moves().unwrap();
            panic!("reversal missed its cut");
        }
        "folder" => ("notes", "archive", mixed_folder()),
        "pair" | "alias" => (FILE, BESIDE, legacy_manifest(child.scenario() == "alias")),
        other => panic!("unexpected move {other}"),
    };
    let versions = versions_of(&manifest);
    let class = MoveClass::classify(&workspace, from, to).unwrap();
    let rename = workspace.plan_rename(from, to, None, &|| false).unwrap();
    let plan = workspace.plan_move(&class, &rename).unwrap();
    let evidence = plan.read_sources(&workspace, manifest).unwrap();
    let sealed = plan.seal(&workspace, evidence).unwrap();
    let mut published = workspace.publish_move(sealed).unwrap();
    verify_move(&workspace, &mut published).unwrap();
    published
        .mark_installed(&workspace, &versions)
        .into_result()
        .unwrap();
    published
        .remove_sources(&workspace, 32)
        .into_result()
        .unwrap();
    panic!("move missed its cut");
}

/// Leave only the directories and the volume selection alive between
/// processes. Each replay opens a fresh workspace and store.
struct Interrupted {
    dir: tempfile::TempDir,
    home: tempfile::TempDir,
    store: std::path::PathBuf,
    key: std::path::PathBuf,
    _volume: Option<move_hooks::Fed>,
}

impl Interrupted {
    fn new(folder: bool) -> Self {
        let f = fixture();
        let store = store_root(&f);
        if folder {
            let manifest = mixed_folder();
            for source in manifest.sources {
                std::fs::write(f.disk().join(source.path), TEXT).unwrap();
            }
            for part in manifest.files {
                let name = store.join(store_name(&part.path, part.part));
                std::fs::create_dir_all(name.parent().unwrap()).unwrap();
                if part.part == PartKind::Journal {
                    std::fs::write(name, JOURNAL).unwrap();
                } else {
                    std::fs::write(name, draft_record(&part.path)).unwrap();
                }
            }
        } else {
            make_root(&f);
            seed_pair(&f, FILE);
            std::fs::write(store.join(store_name(FILE, PartKind::Document)), LEGACY).unwrap();
        }
        Self {
            key: f.root().to_path_buf(),
            dir: f.dir,
            home: f._config,
            store,
            _volume: f._volume,
        }
    }

    fn kill(&self, test: &str, scenario: &str, point: Point, nth: usize) {
        let scope = match point {
            Point::Store(_) | Point::PartInstalled | Point::PairRemove => Scope::Store,
            _ => Scope::Tree,
        };
        let at = KillAt { scope, point, nth };
        let config = self.home.path().join("config.toml");
        move_kill_tests::kill(test, scenario, &at, &config, self.dir.path());
    }

    fn record(&self) -> serde_json::Value {
        let dir = self.store.join("moves");
        let names = names_in(&dir);
        assert_eq!(names.len(), 1);
        serde_json::from_slice(&std::fs::read(dir.join(&names[0])).unwrap()).unwrap()
    }

    fn restarts(&self, renumber: bool, faults: &[Fail], pass: impl FnMut(&Arc<Workspace>, usize)) {
        let _renumbered = renumber.then(|| move_hooks::renumber(&self.key, 0x1000));
        let config = self.home.path().join("config.toml");
        move_kill_tests::restarts(&config, self.dir.path(), faults, pass);
    }
}

#[test]
fn replay_restores_legacy_bytes_and_case_intermediates_and_refuses_damage() {
    if let Some(child) = move_kill_tests::child() {
        editor_move_child(child);
    }
    let test = move_kill_tests::test_path(
        module_path!(),
        "replay_restores_legacy_bytes_and_case_intermediates_and_refuses_damage",
    );
    let leg = Point::Store(StoreStage::TreeRename);
    let versions = versions_of(&legacy_manifest(false));
    for renumber in [false, true] {
        // A user can put the moved file back before reopening, even after
        // its old recovery files have been removed.
        for (scenario, point, nth, back) in [
            ("pair", Point::SourcesRemoved, 1, true),
            ("pair", Point::PartInstalled, 1, true),
            ("alias", Point::SourcesRemoved, 1, true),
            ("pair", leg, 2, false),
            ("pair", leg, 2, true),
            ("alias", leg, 4, false),
            ("alias", leg, 4, true),
            ("alias", leg, 6, true),
            ("pair", Point::SourcesRemoved, 1, false),
        ] {
            let tree = Interrupted::new(false);
            tree.kill(&test, scenario, point, nth);
            let store = &tree.store;
            if point == leg {
                assert_eq!(names_in(&store.join(BETWEEN_DIR)).len(), 1);
            }
            if back {
                std::fs::rename(tree.dir.path().join(BESIDE), tree.dir.path().join(FILE)).unwrap();
            }
            tree.restarts(renumber, &[], |workspace, pass| {
                let log = move_hooks::log(&[store]);
                let mut replay = workspace.replay_moves().unwrap();
                assert!(
                    replay.pending.is_empty(),
                    "{scenario} {point:?} {nth} {back}: {:?}",
                    replay.pending
                );
                assert!(replay.held.is_empty());
                if back {
                    assert_eq!(replay.restored.len(), usize::from(pass == 0));
                    assert!(names_in(&store.join("moves")).is_empty());
                    if scenario == "alias" {
                        for (point, item) in stages_in(
                            &log.entries(),
                            &[StoreStage::NewPublish, StoreStage::Unlink],
                        ) {
                            assert!(
                                !item.starts_with("v1/"),
                                "an alias is never copied or removed: {point:?} {item}"
                            );
                        }
                    }
                } else if pass == 0 {
                    let mut value = replay.resumed.pop().unwrap();
                    if point == Point::SourcesRemoved {
                        assert!(matches!(
                            value.remove_sources(workspace, 1),
                            Outcome::NotDone(_)
                        ));
                        assert!(matches!(
                            value.mark_installed(workspace, &versions),
                            Outcome::NotDone(_)
                        ));
                    }
                    verify_move(workspace, &mut value).unwrap();
                    value
                        .mark_installed(workspace, &versions)
                        .into_result()
                        .unwrap();
                    assert_eq!(value.remove_sources(workspace, 1).into_result().unwrap(), 0);
                    value.commit(workspace).into_result().unwrap();
                } else {
                    assert_eq!(replay.completed.len(), 1);
                }
                if point == leg && pass == 0 {
                    let entries = log.entries();
                    let first = first_at(&entries, Point::Store(StoreStage::PlacedEnd)).unwrap();
                    let next = first_at(&entries, leg).unwrap();
                    assert!(first < next, "the name between is proved before moving it");
                }
                let (here, gone, root, old_root) = if back {
                    (FILE, BESIDE, ROOT, BESIDE_ROOT)
                } else {
                    (BESIDE, FILE, BESIDE_ROOT, ROOT)
                };
                let read = |part| std::fs::read(store.join(store_name(here, part))).unwrap();
                let expected = if back {
                    LEGACY.to_vec()
                } else {
                    draft_record(BESIDE)
                };
                assert_eq!(read(PartKind::Document), expected);
                assert_eq!(read(PartKind::Journal), JOURNAL);
                assert_eq!(
                    std::fs::read(store.join(root).join("record")).unwrap(),
                    b"history"
                );
                assert!(!store.join(old_root).try_exists().unwrap());
                for kind in [PartKind::Document, PartKind::Journal] {
                    assert!(!store.join(store_name(gone, kind)).try_exists().unwrap());
                }
                assert!(names_in(&store.join(BETWEEN_DIR)).is_empty());
            });
        }

        // Neither an old source nor a damaged destination may authorize
        // the installed switch or the cleanup of the only good copy.
        for (cut, at, kind, back) in [
            (Point::Published, FILE, PartKind::Document, false),
            (Point::Published, FILE, PartKind::Journal, false),
            (Point::PairRemove, BESIDE, PartKind::Document, false),
            (Point::PairRemove, BESIDE, PartKind::Document, true),
            (Point::SourcesRemoved, BESIDE, PartKind::Document, true),
            (Point::PairRemove, FILE, PartKind::Document, true),
        ] {
            let tree = Interrupted::new(false);
            tree.kill(&test, "pair", cut, 1);
            if back {
                std::fs::rename(tree.dir.path().join(BESIDE), tree.dir.path().join(FILE)).unwrap();
            }
            let damaged = tree.store.join(store_name(at, kind));
            std::fs::write(&damaged, b"damage").unwrap();
            let open = tree.record();
            tree.restarts(renumber, &[], |workspace, _| {
                let mut replay = workspace.replay_moves().unwrap();
                if back {
                    assert_eq!(replay.pending.len(), 1);
                    assert_eq!(replay.pending[0].cause(), PendingCause::DamagedPart);
                    assert!(tree
                        .store
                        .join(store_name(BESIDE, kind))
                        .try_exists()
                        .unwrap());
                    if cut == Point::SourcesRemoved {
                        assert!(!tree
                            .store
                            .join(store_name(FILE, kind))
                            .try_exists()
                            .unwrap());
                    }
                } else {
                    let mut value = replay.resumed.pop().unwrap();
                    value.install_root(workspace).into_result().unwrap();
                    let mut parts = value.verified_parts(workspace);
                    if kind == PartKind::Document {
                        let journal = parts.next_part().unwrap().unwrap();
                        parts.install(journal).into_result().unwrap();
                    }
                    assert!(matches!(parts.next_part(), Some(Err(_))));
                    assert!(matches!(
                        value.mark_installed(workspace, &versions),
                        Outcome::NotDone(_)
                    ));
                    assert!(matches!(
                        value.remove_sources(workspace, 1),
                        Outcome::NotDone(_)
                    ));
                    if cut == Point::Published {
                        assert!(!tree
                            .store
                            .join(store_name(BESIDE, kind))
                            .try_exists()
                            .unwrap());
                    }
                }
                assert_eq!(std::fs::read(&damaged).unwrap(), b"damage");
                assert_eq!(tree.record(), open);
            });
        }

        // A previous process put a file or a root back but never synced
        // its directory. A failed proof cannot be counted as a restore.
        for (cut, fail, item) in [
            (
                StoreStage::NewDirSync,
                StoreStage::ProveDirSync,
                "v1/documents/notes",
            ),
            (StoreStage::TreeFromSync, StoreStage::PlacedSync, ROOT_DIR),
        ] {
            let tree = Interrupted::new(false);
            tree.kill(&test, "pair", Point::SourcesRemoved, 1);
            std::fs::rename(tree.dir.path().join(BESIDE), tree.dir.path().join(FILE)).unwrap();
            tree.kill(&test, "reverse", Point::Store(cut), 1);
            let fault = Fail {
                scope: Scope::Store,
                point: Point::Store(fail),
                item: item.to_string(),
            };
            tree.restarts(renumber, &[fault], |workspace, pass| {
                let log = move_hooks::log(&[&tree.store]);
                let replay = workspace.replay_moves().unwrap();
                if pass == 0 {
                    assert_eq!(replay.pending.len(), 1);
                    assert_eq!(tree.record()["state"], "Open");
                    if cut == StoreStage::NewDirSync {
                        assert!(tree
                            .store
                            .join(store_name(BESIDE, PartKind::Document))
                            .try_exists()
                            .unwrap());
                    }
                } else {
                    assert_eq!(replay.restored.len(), 1);
                    assert_eq!(
                        std::fs::read(tree.store.join(store_name(FILE, PartKind::Document)))
                            .unwrap(),
                        LEGACY
                    );
                    if cut == StoreStage::NewDirSync {
                        let entries = log.entries();
                        let index = |stage, path| {
                            entries
                                .iter()
                                .position(|(p, s)| *p == Point::Store(stage) && *s == path)
                                .unwrap()
                        };
                        let proved =
                            index(StoreStage::ProveEnd, store_name(FILE, PartKind::Document));
                        let removed =
                            index(StoreStage::Unlink, store_name(BESIDE, PartKind::Document));
                        assert!(proved < removed);
                    }
                }
            });
        }
    }
}

#[test]
fn replay_reverses_only_declared_store_entries() {
    let f = fixture();
    let mut published = published_bare(&f, BESIDE);
    let store = store_root(&f);
    let target = store.join(BESIDE_ROOT);
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("record"), b"another history").unwrap();
    verify_move(&f.workspace, &mut published).unwrap();
    drop(published);
    std::fs::rename(f.disk().join(BESIDE), f.disk().join(FILE)).unwrap();
    let replay = f.workspace.replay_moves().unwrap();
    assert_eq!(replay.restored.len(), 1);
    assert_eq!(
        std::fs::read(target.join("record")).unwrap(),
        b"another history"
    );
    assert!(!store.join(ROOT).try_exists().unwrap());

    // The sibling's record even holds the expected bytes. A declaration
    // alone does not make that sibling the file we moved.
    let f = fixture();
    seed_pair(&f, FILE);
    let store = store_root(&f);
    let sibling = store_name("notes/sibling.md", PartKind::Document);
    std::fs::write(store.join(&sibling), draft_record(BESIDE)).unwrap();
    std::fs::remove_file(store.join(store_name(FILE, PartKind::Document))).unwrap();
    let mut manifest = aliased(BESIDE);
    manifest.aliases[1].from = sibling.clone();
    drop(published_by(&f, FILE, BESIDE, manifest, MoveLeg::Native));
    std::fs::rename(f.disk().join(BESIDE), f.disk().join(FILE)).unwrap();
    let replay = f.workspace.replay_moves().unwrap();
    assert_eq!(replay.pending.len(), 1);
    assert_eq!(
        std::fs::read(store.join(sibling)).unwrap(),
        draft_record(BESIDE)
    );
}

#[test]
fn replay_compares_each_represented_file_with_its_sealed_evidence() {
    if let Some(child) = move_kill_tests::child() {
        editor_move_child(child);
    }
    let test = move_kill_tests::test_path(
        module_path!(),
        "replay_compares_each_represented_file_with_its_sealed_evidence",
    );
    for renumber in [false, true] {
        let tree = Interrupted::new(true);
        tree.kill(&test, "folder", Point::Published, 1);
        let open = tree.record();
        let versions = versions_of(&mixed_folder());
        swap_for_a_copy(&tree.dir.path().join("archive/a.md"));
        let edited = tree.dir.path().join("archive/b.md");
        let modified = std::fs::metadata(&edited).unwrap().modified().unwrap();
        std::fs::write(&edited, b"bravo\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&edited)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let fault = Fail {
            scope: Scope::Tree,
            point: Point::ObserveOpen,
            item: "archive/c.md".to_string(),
        };
        tree.restarts(renumber, &[fault], |workspace, pass| {
            let mut replay = workspace.replay_moves().unwrap();
            let mut published = replay.resumed.pop().unwrap();
            let verified = verify_move(workspace, &mut published);
            let marked = published.mark_installed(workspace, &versions);
            if pass == 0 {
                assert!(verified.is_err());
                assert!(matches!(marked, Outcome::NotDone(_)));
                assert!(matches!(published.commit(workspace), Outcome::NotDone(_)));
                assert_eq!(tree.record(), open);
                return;
            }
            verified.unwrap();
            assert_eq!(
                marked.into_result().unwrap(),
                vec![
                    (FILE.to_string(), Relation::Contradicted),
                    ("notes/b.md".to_string(), Relation::Rewritten),
                    ("notes/c.md".to_string(), Relation::Same),
                    ("notes/d.excalidraw".to_string(), Relation::Same),
                ]
            );
            assert_eq!(
                published
                    .remove_sources(workspace, 32)
                    .into_result()
                    .unwrap(),
                0
            );
            let mapping = published.commit(workspace).into_result().unwrap();
            assert_eq!(mapping.lineages().count(), 3);
            let done = tree.record();
            assert_eq!(done["state"], "Done");
            assert_eq!(done["sources"], open["sources"]);
            for i in 0..3 {
                for field in ["id", "len", "sha256"] {
                    assert_eq!(
                        done["moved_lineages"][i]["landed"][field],
                        open["sources"][i][field]
                    );
                }
            }
        });
    }
}

#[cfg(unix)]
#[test]
fn an_observed_read_requires_its_folder_without_a_link() {
    let f = fixture();
    let read = f.observe(FILE);
    assert_saw(&read, Saw::Read, FILE);
    std::fs::rename(f.disk().join("notes"), f.disk().join("other")).unwrap();
    std::os::unix::fs::symlink("other", f.disk().join("notes")).unwrap();
    assert!(read.into_looked(&f.workspace).is_err());
}

#[test]
fn an_observed_read_cannot_borrow_another_workspaces_root() {
    let original = fixture();
    let other = fixture();
    let read = original.observe(FILE);
    assert_saw(&read, Saw::Read, FILE);
    assert!(read.into_looked(&other.workspace).is_err());
}
