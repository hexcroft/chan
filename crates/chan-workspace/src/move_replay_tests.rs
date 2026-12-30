//! The replay of a workspace's moves: what a pass reads, owns and proves
//! before it decides; how it settles a reservation, a move whose seal was
//! cut short before its placeholder was witnessed; and how it settles any
//! other move from what its private names and its two visible names hold.
//! Every test here runs on a volume a move test picks
//! ([`move_hooks::volume`]). A reservation, a witnessed placeholder and a
//! probe name are of the Unix shape: the tests and the arms that need one
//! are Unix only, and every other test runs on every platform.

#[path = "move_replay_crash_tests.rs"]
mod crash;

use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

use crate::error::ChanError;
use crate::file_identity::FileNumber;
use crate::library::Library;
use crate::move_hooks::{self, Observing, Point, Transition};
#[cfg(unix)]
use crate::move_intent::tests::{OPEN_EXT4, OPEN_EXT4_ID};
use crate::move_kill_tests::{self, Child, Fail, KillAt, Scope};
use crate::sidecar_store::stages::Stage;
use crate::sidecar_store::Outcome;
use crate::{
    HeldMove, HeldPath, HeldPhase, MoveArm, MoveClass, MoveFault, MoveLeg, MoveManifest, MovePlan,
    MoveReplay, MoveSource, MovedLineage, PendingCause, PrivateRole, PublishedMove, RawDomain,
    SealedMove, SourceKind, SourceState, Workspace,
};

/// The fixture's one file, what it holds, and the names the tests move it
/// to: into another folder, and to another case of its own name.
const FILE: &str = "notes/a.md";
const TEXT: &str = "alpha\n";
const MOVED: &str = "archive/a.md";
const CASED: &str = "notes/A.md";

/// The folder the folder moves take, which holds one plain file and no
/// editor state, and where they take it: from the fixture's folder `notes`
/// to its folder `archive`, two folders neither of which is the root or
/// lies under the other.
const FOLDER: &str = "notes/d";
const FOLDER_MOVED: &str = "archive/d";

const EPOCH: &str = "00112233445566778899aabbccddeeff";

/// How long a test waits for another thread to reach a step.
#[cfg(unix)]
const BOUND: Duration = Duration::from_secs(60);

/// A registered workspace over a directory of its own, closed, that holds
/// the file `notes/a.md` and an empty folder `archive`.
struct Tree {
    /// The library's configuration file.
    config: PathBuf,
    /// The root as the workspace knows it: the key of every point and feed.
    key: PathBuf,
    /// The root of the workspace's editor store, the scope of its stages.
    store: PathBuf,
    root: tempfile::TempDir,
    _home: tempfile::TempDir,
}

fn tree() -> Tree {
    tree_in(tempfile::tempdir().unwrap())
}

fn tree_in(root: tempfile::TempDir) -> Tree {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("notes")).unwrap();
    std::fs::create_dir(root.path().join("archive")).unwrap();
    std::fs::write(root.path().join(FILE), TEXT).unwrap();
    let config = home.path().join("config.toml");
    let library = Library::open_at(config.clone()).unwrap();
    library.register_workspace(root.path()).unwrap();
    let workspace = open(&library, root.path());
    let key = workspace.root().to_path_buf();
    let store = workspace.editor_sessions().unwrap().root().to_path_buf();
    Tree {
        config,
        key,
        store,
        root,
        _home: home,
    }
}

impl Tree {
    /// Where the root-relative `rel` is on disk.
    fn disk(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }
}

fn open(library: &Library, root: &Path) -> Arc<Workspace> {
    let workspace = library.open_workspace(root).unwrap();
    workspace.stop_open_recovery();
    workspace
}

/// The tree with its workspace open, its moves stable by the volume a move
/// test picks.
#[cfg(unix)]
struct Fixture {
    workspace: Arc<Workspace>,
    library: Library,
    tree: Tree,
    _volume: move_hooks::Fed,
}

#[cfg(unix)]
fn fixture() -> Fixture {
    let tree = tree();
    let library = Library::open_at(tree.config.clone()).unwrap();
    let workspace = open(&library, tree.root.path());
    let volume = move_hooks::volume(&tree.key);
    Fixture {
        workspace,
        library,
        tree,
        _volume: volume,
    }
}

#[cfg(unix)]
impl Fixture {
    /// Close the library and the workspace and open both again, as a
    /// restart does.
    fn restart(self) -> Self {
        let Fixture {
            workspace,
            library,
            tree,
            _volume,
        } = self;
        drop((workspace, library));
        let library = Library::open_at(tree.config.clone()).unwrap();
        let workspace = open(&library, tree.root.path());
        Fixture {
            workspace,
            library,
            tree,
            _volume,
        }
    }
}

/// The manifest of a move that carries the fixture's file as a document
/// with its history, to `to`.
fn carrying(to: &str) -> MoveManifest {
    MoveManifest {
        lineages: vec![MovedLineage {
            path: FILE.to_string(),
            epoch: EPOCH.to_string(),
            new_path: to.to_string(),
        }],
        sources: vec![MoveSource {
            path: FILE.to_string(),
            new_path: to.to_string(),
            kind: SourceKind::Document,
            state: SourceState::Clean,
            vouched: None,
        }],
        ..MoveManifest::default()
    }
}

/// Plan the move of the fixture's file to `to`, which must be planned
/// once, with the stable class, as a recorded move.
#[track_caller]
fn planned(workspace: &Workspace, to: &str) -> MovePlan {
    planned_from(workspace, FILE, to)
}

/// Plan the move of `from` to `to`, which must be planned once, with the
/// stable class, as a recorded move.
#[track_caller]
fn planned_from(workspace: &Workspace, from: &str, to: &str) -> MovePlan {
    let log = move_hooks::log(&[workspace.root()]);
    let class = MoveClass::classify(workspace, from, to).unwrap();
    let rename = workspace.plan_rename(from, to, None, &|| false).unwrap();
    let plan = workspace.plan_move(&class, &rename).unwrap();
    let entries = log.entries().into_iter();
    let classified: Vec<(MoveArm, String)> = entries
        .filter_map(|(point, item)| match point {
            Point::Classified(arm) => Some((arm, item)),
            _ => None,
        })
        .collect();
    assert_eq!(
        classified,
        [(MoveArm::Stable, from.to_string())],
        "the move of {from} to {to} is planned once, with its class"
    );
    assert_eq!(plan.arm(), MoveArm::Stable, "the plan of {from} to {to}");
    plan
}

/// Plan, read and seal the move of the fixture's file to `to`.
fn seal(workspace: &Workspace, to: &str) -> std::result::Result<SealedMove, MoveFault> {
    let plan = planned(workspace, to);
    let evidence = plan.read_sources(workspace, carrying(to)).unwrap();
    plan.seal(workspace, evidence)
}

/// Plan, read and seal the move of the fixture's folder `notes` to
/// `archive/notes`, the folder's one file represented.
#[cfg(unix)]
fn seal_folder(workspace: &Workspace) -> std::result::Result<SealedMove, MoveFault> {
    let plan = planned_from(workspace, "notes", "archive/notes");
    let manifest = MoveManifest {
        sources: carrying("archive/notes/a.md").sources,
        ..MoveManifest::default()
    };
    let evidence = plan.read_sources(workspace, manifest).unwrap();
    plan.seal(workspace, evidence)
}

/// Run the move of the fixture's file to `to` in this process to its done
/// record, every step `Done`, and let it go: the move's id.
#[cfg(unix)]
#[track_caller]
fn committed(workspace: &Workspace, to: &str) -> String {
    let sealed = seal(workspace, to);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move to {to} is not sealed: {fault:?}"));
    let id = sealed.intent_id().to_string();
    let published = workspace.publish_move(sealed);
    let mut published =
        published.unwrap_or_else(|fault| panic!("the move to {to} is not published: {fault:?}"));
    let root = published.install_root(workspace);
    assert!(
        matches!(root, Outcome::Done(())),
        "the histories' root: {root:?}"
    );
    let mut parts = published.verified_parts(workspace);
    while let Some(part) = parts.next_part() {
        let part = part.unwrap_or_else(|error| panic!("a part is not verified: {error}"));
        let installed = parts.install(part);
        assert!(
            matches!(installed, Outcome::Done(())),
            "a part is installed: {installed:?}"
        );
    }
    let versions = [(FILE.to_string(), None)].into_iter().collect();
    let marked = published.mark_installed(workspace, &versions);
    assert!(matches!(marked, Outcome::Done(_)), "the switch: {marked:?}");
    let removed = published.remove_sources(workspace, 32);
    assert!(
        matches!(removed, Outcome::Done(0)),
        "the sources: {removed:?}"
    );
    let done = published.commit(workspace);
    assert!(
        matches!(done, Outcome::Done(_)),
        "the done record: {done:?}"
    );
    id
}

/// Seal the move of the fixture's file to `to` with the first sync of the
/// store's `moves` failing, so that the seal answers `Uncertain` with its
/// open record at its name and nothing made in the tree: a reservation,
/// owned by the value answered.
#[cfg(unix)]
#[track_caller]
fn uncertain(f: &Fixture, to: &str) -> Box<SealedMove> {
    let plan = planned(&f.workspace, to);
    let evidence = plan.read_sources(&f.workspace, carrying(to)).unwrap();
    let failing = move_hooks::fail_at(&f.tree.store, "moves", Point::Store(Stage::NewDirSync), 1);
    let sealed = plan.seal(&f.workspace, evidence);
    drop(failing);
    match sealed {
        Err(MoveFault::Uncertain { sealed, .. }) => sealed,
        other => panic!("the seal of {FILE} to {to} was to be uncertain: {other:?}"),
    }
}

/// A held envelope as these tests compare it: its move, each path it
/// holds with the path's new path and phase, and each private name it owes
/// with its role.
type Held = (
    String,
    Vec<(String, String, HeldPhase)>,
    Vec<(String, PrivateRole)>,
);

/// What a replay answered, as these tests compare it, every list whole.
#[derive(Debug, Default, PartialEq, Eq)]
struct Summary {
    unreadable: Vec<String>,
    live: Vec<String>,
    resumed: Vec<(String, MoveLeg)>,
    restored: Vec<(String, String, String)>,
    completed: Vec<String>,
    held: Vec<Held>,
    pending: Vec<(String, PendingCause, Option<String>)>,
}

fn held_of(held: &HeldMove) -> Held {
    let paths = held.paths().iter();
    let paths = paths.map(|path| (path.path.clone(), path.new_path.clone(), path.phase));
    let debts = held.debts().iter();
    let debts = debts.map(|debt| (debt.path().to_string(), debt.role()));
    (
        held.intent_id().to_string(),
        paths.collect(),
        debts.collect(),
    )
}

fn summary(replay: &MoveReplay) -> Summary {
    let restored = replay.restored.iter().map(|restored| {
        let (id, src, dst) = (restored.intent_id(), restored.src(), restored.dst());
        (id.to_string(), src.to_string(), dst.to_string())
    });
    let pending = replay.pending.iter().map(|pending| {
        let private = pending.private_name().map(str::to_string);
        (pending.intent_id().to_string(), pending.cause(), private)
    });
    let resumed = replay.resumed.iter().map(|published| {
        let id = published.intent().intent_id().to_string();
        (id, published.leg())
    });
    Summary {
        unreadable: replay.unreadable.clone(),
        live: replay.live.clone(),
        resumed: resumed.collect(),
        restored: restored.collect(),
        completed: replay
            .completed
            .iter()
            .map(|done| done.intent_id().to_string())
            .collect(),
        held: replay.held.iter().map(held_of).collect(),
        pending: pending.collect(),
    }
}

/// The names in `dir`, sorted; a directory that is not there holds none.
fn listed(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The names in `dir` the atomic writer gives its temporaries.
#[cfg(unix)]
fn temporaries(dir: &Path) -> Vec<String> {
    let names = listed(dir).into_iter();
    names
        .filter(|name| crate::fs_ops::is_made_temp_name(name))
        .collect()
}

/// The device, the inode and the bytes of what `path` names, the bytes
/// where they can be read; `None` where nothing is there.
#[cfg(unix)]
fn snapshot(path: &Path) -> Option<(u64, u64, Option<Vec<u8>>)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino(), std::fs::read(path).ok()))
}

/// Every entry under a tree's root by its root-relative path, sorted, each
/// with what [`snapshot`] reads of it.
#[cfg(unix)]
type Entries = Vec<(String, Option<(u64, u64, Option<Vec<u8>>)>)>;

/// The user's tree as these tests compare it: every entry under the
/// tree's root, no link followed ([`Entries`]).
#[cfg(unix)]
fn user_tree(tree: &Tree) -> Entries {
    let mut entries = Vec::new();
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        for name in listed(&tree.disk(&folder)) {
            let rel = if folder.is_empty() {
                name
            } else {
                format!("{folder}/{name}")
            };
            let path = tree.disk(&rel);
            if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                folders.push(rel.clone());
            }
            entries.push((rel, snapshot(&path)));
        }
    }
    entries.sort();
    entries
}

/// The names in the store's two directories of move records, `moves` and
/// `moves-held`.
fn records(tree: &Tree) -> (Vec<String>, Vec<String>) {
    let (moves, held) = (tree.store.join("moves"), tree.store.join("moves-held"));
    (listed(&moves), listed(&held))
}

/// The volume of the tree's root, as a move test that picked it reads it.
fn root_domain(tree: &Tree) -> RawDomain {
    let root = cap_std::fs::Dir::open_ambient_dir(&tree.key, cap_std::ambient_authority());
    let read = crate::move_volume::read_domain(&root.unwrap()).unwrap();
    move_hooks::relabelled(&tree.key, read)
}

/// `domain` as the read of another volume of the same filesystem: its
/// filesystem id, its UUID, or its GUID and serial number, is another.
fn elsewhere(domain: RawDomain) -> RawDomain {
    let mut other = domain;
    match &mut other {
        RawDomain::Linux { fsid, .. } => fsid[0] ^= 1,
        RawDomain::Mac { volume_uuid, .. } => volume_uuid.get_or_insert([0; 16])[0] ^= 1,
        RawDomain::Windows {
            volume_guid,
            serial,
            ..
        } => another_volume(volume_guid, serial),
        RawDomain::Other => panic!("the root of a move test reads a volume of no known shape"),
    }
    other
}

/// `domain` as the read of an entry behind another mount: its mount id, or
/// on macOS its device, is another; on Windows it is on another volume.
fn behind_another_mount(domain: RawDomain) -> RawDomain {
    let mut other = domain;
    match &mut other {
        RawDomain::Linux { mount_id, .. } => *mount_id = Some(mount_id.map_or(1, |id| id ^ 1)),
        RawDomain::Mac { dev, .. } => *dev ^= 1,
        RawDomain::Windows {
            volume_guid,
            serial,
            ..
        } => another_volume(volume_guid, serial),
        RawDomain::Other => panic!("the root of a move test reads a volume of no known shape"),
    }
    other
}

/// The GUID and the serial number of another Windows volume than the one
/// `volume_guid` and `serial` name.
fn another_volume(volume_guid: &mut Option<String>, serial: &mut u64) {
    *serial ^= 1;
    let guid = volume_guid
        .as_deref()
        .unwrap_or("00000000-0000-0000-0000-000000000000");
    *volume_guid = Some(format!("{guid}-elsewhere"));
}

/// `number` as the number of an entry on another device, or on another
/// volume: its device, or its volume serial number, is another, and its
/// inode or its file id the same.
fn on_another_device(number: FileNumber) -> FileNumber {
    let stamp = number.stamp();
    if stamp.dev.is_some() {
        return number.shifted(1);
    }
    let mut id = [0u8; 16];
    for (at, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&stamp.id[2 * at..2 * at + 2], 16).unwrap();
    }
    move_hooks::number_of_id_info(number.device() ^ 1, id)
}

/// Replace the tree's root directory by a new one at its path, holding the
/// same entries, each moved into it by a rename.
fn replace_root(tree: &Tree) {
    let root = tree.root.path();
    let mut aside = root.as_os_str().to_owned();
    aside.push("-replaced");
    let aside = PathBuf::from(aside);
    std::fs::rename(root, &aside).unwrap();
    std::fs::create_dir(root).unwrap();
    for entry in std::fs::read_dir(&aside).unwrap() {
        let name = entry.unwrap().file_name();
        std::fs::rename(aside.join(&name), root.join(&name)).unwrap();
    }
    std::fs::remove_dir(&aside).unwrap();
}

/// The private names of the one move the tree's store has a record of,
/// from its open record, as root-relative paths.
#[cfg(unix)]
#[derive(Clone, Debug)]
struct Names {
    id: String,
    private: String,
    probe: String,
    spare: Option<String>,
}

#[cfg(unix)]
impl Names {
    fn of(&self, role: PrivateRole) -> &str {
        match role {
            PrivateRole::PrivateLeaf => &self.private,
            PrivateRole::ProbeLeaf => &self.probe,
            PrivateRole::CaseSpare => self.spare.as_deref().expect("a spare is sealed"),
            PrivateRole::Beside => panic!("no beside name is sealed"),
        }
    }

    /// Every private name, in the sequence a debt owes them.
    fn all(&self) -> Vec<(String, PrivateRole)> {
        let mut all = vec![
            (self.private.clone(), PrivateRole::PrivateLeaf),
            (self.probe.clone(), PrivateRole::ProbeLeaf),
        ];
        all.extend(
            self.spare
                .clone()
                .map(|spare| (spare, PrivateRole::CaseSpare)),
        );
        all
    }
}

#[cfg(unix)]
#[track_caller]
fn names(tree: &Tree, to: &str) -> Names {
    let moves = tree.store.join("moves");
    let records: Vec<String> = listed(&moves)
        .into_iter()
        .filter(|name| !crate::fs_ops::is_made_temp_name(name))
        .collect();
    assert_eq!(records.len(), 1, "one move's record: {records:?}");
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(moves.join(&records[0])).unwrap()).unwrap();
    let id = records[0].trim_end_matches(".json").to_string();
    let leaf = |value: &serde_json::Value| value.as_str().map(str::to_string);
    let to_folder = to.rsplit_once('/').map_or("", |(folder, _)| folder);
    Names {
        id,
        private: format!("notes/{}", leaf(&record["private_leaf"]).unwrap()),
        probe: format!("{to_folder}/{}", leaf(&record["probe_leaf"]).unwrap()),
        spare: leaf(&record["case_spare"]["leaf"]).map(|spare| format!("notes/{spare}")),
    }
}

/// The bytes of the move `id`'s open record, `None` where there is none.
fn open_bytes(tree: &Tree, id: &str) -> Option<Vec<u8>> {
    std::fs::read(tree.store.join(format!("moves/{id}.json"))).ok()
}

/// Pairs of words a held envelope's file spells: a path with its phase, or
/// a private name with its role.
#[cfg(unix)]
type Spelled = Vec<(String, String)>;

/// The held envelope of the move `id` as its file spells it: each path
/// held with its phase, and each private name owed with its role.
#[cfg(unix)]
fn envelope(tree: &Tree, id: &str) -> Option<(Spelled, Spelled)> {
    let bytes = std::fs::read(tree.store.join(format!("moves-held/{id}.json"))).ok()?;
    let held: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let pairs = |list: &serde_json::Value, second: &str| -> Spelled {
        let list = list.as_array().unwrap().iter();
        list.map(|entry| {
            let text = |key: &str| entry[key].as_str().unwrap().to_string();
            (text("path"), text(second))
        })
        .collect()
    };
    Some((
        pairs(&held["paths"], "phase"),
        pairs(&held["private_pending"], "role"),
    ))
}

/// The roles, as a held envelope's file spells them.
#[cfg(unix)]
fn role_word(role: PrivateRole) -> String {
    match role {
        PrivateRole::PrivateLeaf => "private_leaf",
        PrivateRole::ProbeLeaf => "probe_leaf",
        PrivateRole::CaseSpare => "case_spare",
        PrivateRole::Beside => "beside",
    }
    .to_string()
}

/// Say on standard output, as the kill driver reads it, each class a move
/// under `root` was planned with and each leg one took.
fn dispatching(root: &Path) -> Observing {
    let root = root.to_path_buf();
    move_hooks::observe(move |reached| {
        if reached.scope == root {
            let taken = match reached.point {
                Point::Classified(arm) => Some(format!("{arm:?}")),
                Point::LegTaken(leg) => Some(format!("{leg:?}")),
                _ => None,
            };
            if let Some(taken) = taken {
                let mut out = io::stdout().lock();
                let _ = write!(out, "\ndispatch {taken}\n").and_then(|()| out.flush());
            }
        }
        Ok(())
    })
}

/// What the child of a kill in these tests does: it opens the workspace it
/// was given, picks the volume of a move test, says each class its moves
/// are planned with and each leg they take, arms its kill point and runs
/// its scenario: `seal` seals the move of the fixture's file to
/// `archive/a.md`, `spare` the change of its name's case to `notes/A.md`,
/// and `replay` replays the workspace's moves; `document` seals and
/// publishes the move of the fixture's file to `archive/a.md` as a
/// document with its history, `file` the same move as a file with no
/// editor state, and `folder` the move of the folder `notes/d`, with no
/// editor state, to `archive/d`. Every child was to be killed inside its
/// scenario.
fn child_runs(child: &Child) -> ! {
    let library = Library::open_at(child.config().to_path_buf()).unwrap();
    let workspace = open(&library, child.root());
    let _volume = move_hooks::volume(workspace.root());
    let _dispatch = dispatching(workspace.root());
    let _armed = child.arm(&workspace);
    let ran = match child.scenario() {
        "seal" => format!("{:?}", seal(&workspace, MOVED)),
        "spare" => {
            let _fed = move_hooks::feed_case_only(workspace.root(), FILE);
            format!("{:?}", seal(&workspace, CASED))
        }
        "replay" => format!("{:?}", workspace.replay_moves().map(|done| summary(&done))),
        "document" => published(&workspace, FILE, MOVED, carrying(MOVED)),
        "file" => published(&workspace, FILE, MOVED, MoveManifest::default()),
        #[cfg(unix)]
        "link" => {
            let _native_off = crate::no_replace::native_off::scope();
            published(&workspace, FILE, MOVED, MoveManifest::default())
        }
        "case-folder" => {
            let _fed = move_hooks::feed_case_only(workspace.root(), FOLDER);
            published(&workspace, FOLDER, "notes/D", MoveManifest::default())
        }
        "folder" => published(&workspace, FOLDER, FOLDER_MOVED, MoveManifest::default()),
        other => panic!("no scenario {other}"),
    };
    panic!(
        "the {} child ran past its kill point: {ran}",
        child.scenario()
    );
}

/// A point of a seal of the workspace root's tree.
fn tree_at(point: Point) -> KillAt {
    KillAt {
        scope: Scope::Tree,
        point,
        nth: 1,
    }
}

/// A point of the store's.
fn store_at(point: Point) -> KillAt {
    KillAt {
        scope: Scope::Store,
        point,
        nth: 1,
    }
}

/// Plan, read and seal the move of `from` to `to` that carries `manifest`,
/// and publish it: what the publication answered, the value let go.
fn published(workspace: &Workspace, from: &str, to: &str, manifest: MoveManifest) -> String {
    let plan = planned_from(workspace, from, to);
    let evidence = plan.read_sources(workspace, manifest).unwrap();
    let sealed = plan.seal(workspace, evidence);
    let sealed =
        sealed.unwrap_or_else(|fault| panic!("the move of {from} is not sealed: {fault:?}"));
    let published = workspace.publish_move(sealed);
    format!("{:?}", published.map(|published| published.leg()))
}

/// Make the folder the folder moves take, `notes/d`, holding one plain
/// file.
fn with_folder(tree: &Tree) {
    std::fs::create_dir(tree.disk(FOLDER)).unwrap();
    std::fs::write(tree.disk(FOLDER).join("x.txt"), "a plain file\n").unwrap();
}

/// The id of the one move the tree's store holds a record of in `moves`.
#[track_caller]
fn moved_id(tree: &Tree) -> String {
    let records: Vec<String> = listed(&tree.store.join("moves"))
        .into_iter()
        .filter(|name| !crate::fs_ops::is_made_temp_name(name))
        .collect();
    assert_eq!(records.len(), 1, "one move's record: {records:?}");
    records[0].trim_end_matches(".json").to_string()
}

/// Run the move the child scenario `scenario` makes on a new tree that also
/// holds the folder the folder moves take, in a child killed at `at`: the
/// tree, the move's id, and the class and the legs the child said it took.
fn killed_move(test: &str, scenario: &str, at: &KillAt) -> (Tree, String, Vec<String>) {
    let tree = tree();
    with_folder(&tree);
    let killed = move_kill_tests::kill(test, scenario, at, &tree.config, tree.root.path());
    let id = moved_id(&tree);
    (tree, id, killed.dispatch)
}

/// What a replay of `workspace` answered, and what finishing each move it
/// resumed answered, each as [`finished`] says.
fn replayed_and_finished(workspace: &Workspace) -> (Summary, Vec<String>) {
    let replay = workspace.replay_moves().unwrap();
    let found = summary(&replay);
    let resumed = replay.resumed.into_iter();
    let finished = resumed.map(|mut published| finished(workspace, &mut published));
    (found, finished.collect())
}

/// Finish the resumed move `published`, one that declares no history, as
/// its caller does: the root of its histories, each part, the installed
/// switch with no version, every source file and the done record. `<id>:
/// done` once the done record is written, and otherwise the step that did
/// not answer `Done` with what it answered.
fn finished(workspace: &Workspace, published: &mut PublishedMove) -> String {
    let id = published.intent().intent_id().to_string();
    let root = published.install_root(workspace);
    if !matches!(root, Outcome::Done(())) {
        return format!("{id}: the root of its histories: {root:?}");
    }
    let mut parts = published.verified_parts(workspace);
    while let Some(part) = parts.next_part() {
        let installed = match part {
            Ok(part) => parts.install(part),
            Err(error) => return format!("{id}: a part: {error}"),
        };
        if !matches!(installed, Outcome::Done(())) {
            return format!("{id}: a part: {installed:?}");
        }
    }
    let marked = published.mark_installed(workspace, &std::collections::HashMap::new());
    if !matches!(marked, Outcome::Done(_)) {
        return format!("{id}: the installed switch: {marked:?}");
    }
    let removed = published.remove_sources(workspace, 32);
    if !matches!(removed, Outcome::Done(0)) {
        return format!("{id}: the source files: {removed:?}");
    }
    match published.commit(workspace) {
        Outcome::Done(_) => format!("{id}: done"),
        other => format!("{id}: the done record: {other:?}"),
    }
}

/// The seal's points after its placeholder was made and before its record
/// witnesses it, where its open record is still the one its first write
/// left: the placeholder's syncs and check, and the witness amendment's
/// steps before its rename.
#[cfg(unix)]
fn unwitnessed_cuts() -> [KillAt; 6] {
    [
        tree_at(Point::PlaceholderFileSync),
        tree_at(Point::PlaceholderDirSync),
        tree_at(Point::PlaceholderCheck),
        store_at(Point::Store(Stage::SwapTempSync)),
        store_at(Point::Store(Stage::SwapReread)),
        store_at(Point::Store(Stage::SwapRename)),
    ]
}

/// One kill of a reservation test: the move sealed in the child (`spare`
/// for the change of case), the point the seal is killed at, the private
/// names that are given a file of another program's before the restarts,
/// and where a second child replaying the workspace is killed, if one is.
#[cfg(unix)]
#[derive(Debug)]
struct Row {
    spare: bool,
    cut: KillAt,
    plant: &'static [PrivateRole],
    replay: Option<KillAt>,
}

#[cfg(unix)]
impl Row {
    fn to(&self) -> &'static str {
        if self.spare {
            CASED
        } else {
            MOVED
        }
    }

    /// The private names that hold an entry once the kills are over, in
    /// the sequence a debt owes them: those given a file, and the one the
    /// seal made its placeholder at, once it was past its create.
    fn occupied(&self, names: &Names) -> Vec<(String, PrivateRole)> {
        let made = match (self.cut.point, self.spare) {
            (Point::PlaceholderCreate, _) => None,
            (_, true) => Some(PrivateRole::CaseSpare),
            (_, false) => Some(PrivateRole::PrivateLeaf),
        };
        let all = names.all().into_iter();
        all.filter(|(_, role)| self.plant.contains(role) || made == Some(*role))
            .collect()
    }
}

/// Plant a file of another program's at each of `roles`' names.
#[cfg(unix)]
fn plant(tree: &Tree, names: &Names, roles: &[PrivateRole]) {
    for role in roles {
        let path = names.of(*role);
        std::fs::write(tree.disk(path), format!("another program's {path}\n")).unwrap();
    }
}

/// Seal in a child killed at `row.cut`, plant the row's files, and kill a
/// second child inside its replay where the row has one: the tree, and the
/// move's names. The dispatch each child said is asserted: the class alone
/// for the seal, since it is killed before any leg, and nothing for a
/// child that only replays.
#[cfg(unix)]
fn killed(test: &str, row: &Row) -> (Tree, Names) {
    let tree = tree();
    let scenario = if row.spare { "spare" } else { "seal" };
    let sealed = move_kill_tests::kill(test, scenario, &row.cut, &tree.config, tree.root.path());
    assert_eq!(
        sealed.dispatch,
        ["Stable"],
        "{row:?}: the class of the move, and no leg"
    );
    let names = names(&tree, row.to());
    plant(&tree, &names, row.plant);
    if let Some(at) = &row.replay {
        let replayed = move_kill_tests::kill(test, "replay", at, &tree.config, tree.root.path());
        assert_eq!(
            replayed.dispatch, [""; 0],
            "{row:?}: no move ran in the replay"
        );
    }
    (tree, names)
}

/// The children a kill test's rows `rows` start: one each, and one more
/// for a row with a kill inside a replay.
#[cfg(unix)]
fn children(rows: &[Row], picked: &[usize]) -> usize {
    let each = |row: &usize| 1 + usize::from(rows[*row].replay.is_some());
    picked.iter().map(each).sum()
}

/// The rows of the reservation test: an ordinary move killed before its
/// placeholder's create with files planted at its private name, at its
/// probe name and at both, and after the create, with the seal's own
/// placeholder alone and with a file planted at the probe name; a change
/// of case killed after the create, the placeholder at its spare, with a
/// file planted at its private name; and an ordinary move killed before
/// the create with files at both names, whose replay is killed at each
/// step of its debt's write and of its open record's removal.
#[cfg(unix)]
fn reservation_rows() -> Vec<Row> {
    use PrivateRole::{PrivateLeaf, ProbeLeaf};
    let create = tree_at(Point::PlaceholderCreate);
    let mut rows = Vec::new();
    for plant in [&[PrivateLeaf][..], &[ProbeLeaf], &[PrivateLeaf, ProbeLeaf]] {
        rows.push(Row {
            spare: false,
            cut: create,
            plant,
            replay: None,
        });
    }
    for cut in unwitnessed_cuts() {
        for plant in [&[][..], &[ProbeLeaf]] {
            rows.push(Row {
                spare: false,
                cut,
                plant,
                replay: None,
            });
        }
    }
    for cut in unwitnessed_cuts() {
        rows.push(Row {
            spare: true,
            cut,
            plant: &[PrivateLeaf],
            replay: None,
        });
    }
    let replay_cuts = [
        store_at(Point::Store(Stage::WalkMkdir)),
        store_at(Point::Store(Stage::NewTempSync)),
        store_at(Point::Store(Stage::NewDirSync)),
        store_at(Point::Durable(Transition::DebtRecorded)),
        store_at(Point::Store(Stage::Unlink)),
    ];
    for at in replay_cuts {
        rows.push(Row {
            spare: false,
            cut: create,
            plant: &[PrivateLeaf, ProbeLeaf],
            replay: Some(at),
        });
    }
    rows
}

/// A move killed while it held only its reservation, nothing witnessed at
/// its private names, is restored at its source by the next restart: every
/// private name that holds an entry, the seal's own unwitnessed
/// placeholder or another program's file, is owed in one held envelope
/// that holds no path, and its occupant is kept; the open record goes. The
/// restart that wrote the envelope reports the move restored and the
/// envelope held; one that finds the envelope reports it held alone. A
/// replay killed inside its own writes leaves either no envelope, which
/// the next restart writes, or the envelope beside the open record, which
/// the next restart proves and keeps while it removes the open record.
#[cfg(unix)]
#[test]
fn a_reservation_kill_restores_the_source_and_keeps_the_occupant() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "a_reservation_kill_restores_the_source_and_keeps_the_occupant",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }

    let rows = reservation_rows();
    let picked = move_kill_tests::rows(rows.len());
    assert_eq!(picked.len(), move_kill_tests::row_count(rows.len()));
    let before = move_kill_tests::spawned();
    for row in &picked {
        let row = &rows[*row];
        let (tree, names) = killed(&test, row);
        let _volume = move_hooks::volume(&tree.key);
        let source = snapshot(&tree.disk(FILE));
        assert_eq!(
            source.as_ref().and_then(|(_, _, bytes)| bytes.clone()),
            Some(TEXT.as_bytes().to_vec()),
            "{row:?}: the kills left the source as it was"
        );
        let occupants: Vec<_> = names
            .all()
            .into_iter()
            .map(|(path, _)| {
                let held = snapshot(&tree.disk(&path));
                (path, held)
            })
            .collect();
        let left = (
            temporaries(&tree.store.join("moves")),
            temporaries(&tree.store.join("moves-held")),
        );

        let found =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &[], |workspace, _| {
                summary(&workspace.replay_moves().unwrap())
            });
        let id = names.id.clone();
        let occupied = row.occupied(&names);
        let held = vec![(id.clone(), vec![], occupied.clone())];
        let wrote_first = !matches!(
            row.replay.map(|at| at.point),
            Some(
                Point::Store(Stage::NewDirSync)
                    | Point::Durable(Transition::DebtRecorded)
                    | Point::Store(Stage::Unlink)
            )
        );
        let restored = (id.clone(), FILE.to_string(), row.to().to_string());
        assert_eq!(
            found[0],
            Summary {
                restored: if wrote_first { vec![restored] } else { vec![] },
                held: held.clone(),
                ..Summary::default()
            },
            "{row:?}: the first restart"
        );
        assert_eq!(
            found[1],
            Summary {
                held,
                ..Summary::default()
            },
            "{row:?}: the second restart finds the debt alone"
        );

        assert_eq!(
            snapshot(&tree.disk(FILE)),
            source,
            "{row:?}: the source keeps its bytes and its number"
        );
        for (path, was) in &occupants {
            assert_eq!(
                &snapshot(&tree.disk(path)),
                was,
                "{row:?}: {path} keeps what it held"
            );
        }
        let owed = occupied
            .iter()
            .map(|(path, role)| (path.clone(), role_word(*role)));
        assert_eq!(
            envelope(&tree, &id),
            Some((vec![], owed.collect())),
            "{row:?}: one envelope owes exactly the names that hold an entry, and holds no path"
        );
        assert_eq!(
            open_bytes(&tree, &id),
            None,
            "{row:?}: no open record is left"
        );
        let mut held_names = left.1.clone();
        held_names.push(format!("{id}.json"));
        held_names.sort();
        assert_eq!(
            (
                listed(&tree.store.join("moves")),
                listed(&tree.store.join("moves-held"))
            ),
            (left.0.clone(), held_names),
            "{row:?}: a temporary a kill left is still there, read by neither restart"
        );
    }
    assert_eq!(
        move_kill_tests::spawned() - before,
        children(&rows, &picked),
        "the children of the rows this run takes"
    );
}

/// What a restart's log shows of one move's records: whether its open
/// record and its envelope were proved, whether the open record was
/// unlinked and whether any step of the store but a read reached its name,
/// and how many looks at a private name and at a source there were.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct Trail {
    open_proved: bool,
    held_proved: bool,
    open_unlinked: bool,
    open_changed: bool,
    private_looks: usize,
    source_looks: usize,
}

#[cfg(unix)]
fn trail(entries: &[(Point, String)], id: &str) -> Trail {
    let (open, held) = (format!("moves/{id}.json"), format!("moves-held/{id}.json"));
    let at = |point: Point, item: &str| {
        let mut entries = entries.iter();
        entries.any(|(reached, of)| *reached == point && of == item)
    };
    let proved = |item: &str| {
        at(Point::Store(Stage::ProveRead), item) && at(Point::Store(Stage::ProveEnd), item)
    };
    let count = |point: Point| {
        entries
            .iter()
            .filter(|(reached, _)| *reached == point)
            .count()
    };
    let mut stages = entries.iter();
    Trail {
        open_proved: proved(&open),
        held_proved: proved(&held),
        open_unlinked: at(Point::Store(Stage::Unlink), &open),
        open_changed: stages.any(|(reached, of)| {
            let read = [Stage::ReadLook, Stage::ReadOpen, Stage::ReadEnd];
            let changed = matches!(reached, Point::Store(stage) if !read.contains(stage));
            changed && *of == open
        }),
        private_looks: count(Point::PrivateLook),
        source_looks: count(Point::ReplaySourceLook),
    }
}

/// A replay killed once its debt is durable and before its open record
/// goes leaves both: the next restart proves both and only removes the open
/// record, with no look at a private name or at the source, and the one
/// after finds the debt alone and only reads the open record's name again,
/// proving, writing and removing nothing there. Killed before the debt's
/// directory was synced, the next restart, whose barrier of that directory
/// fails once, decides nothing and reports nothing held; a second replay in
/// the same process proves the debt and removes the open record, and the
/// restart after finds the debt alone.
#[cfg(unix)]
#[test]
fn a_kill_between_private_debt_and_open_removal_keeps_the_debt_first() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "a_kill_between_private_debt_and_open_removal_keeps_the_debt_first",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }

    use PrivateRole::{PrivateLeaf, ProbeLeaf};
    let create = tree_at(Point::PlaceholderCreate);
    let recorded = Some(store_at(Point::Durable(Transition::DebtRecorded)));
    let rows = [
        Row {
            spare: false,
            cut: create,
            plant: &[PrivateLeaf],
            replay: recorded,
        },
        Row {
            spare: false,
            cut: create,
            plant: &[PrivateLeaf, ProbeLeaf],
            replay: recorded,
        },
        Row {
            spare: false,
            cut: create,
            plant: &[PrivateLeaf],
            replay: Some(store_at(Point::Store(Stage::NewDirSync))),
        },
    ];
    let picked = move_kill_tests::rows(rows.len());
    assert_eq!(picked.len(), move_kill_tests::row_count(rows.len()));
    let before = move_kill_tests::spawned();
    for row in &picked {
        let row = &rows[*row];
        let (tree, names) = killed(&test, row);
        let _volume = move_hooks::volume(&tree.key);
        let id = names.id.clone();
        let occupants: Vec<_> = names
            .all()
            .into_iter()
            .map(|(path, _)| {
                let held = snapshot(&tree.disk(&path));
                (path, held)
            })
            .collect();
        let source = snapshot(&tree.disk(FILE));
        let held = vec![(id.clone(), vec![], row.occupied(&names))];

        if row.replay.map(|at| at.point) == recorded.map(|at| at.point) {
            let found =
                move_kill_tests::restarts(&tree.config, tree.root.path(), &[], |workspace, _| {
                    let log = move_hooks::log(&[workspace.root(), &tree.store]);
                    let replay = summary(&workspace.replay_moves().unwrap());
                    (replay, trail(&log.entries(), &id))
                });
            let first = Trail {
                open_proved: true,
                held_proved: true,
                open_unlinked: true,
                open_changed: true,
                private_looks: 0,
                source_looks: 0,
            };
            assert_eq!(
                found[0],
                (
                    Summary {
                        held: held.clone(),
                        ..Summary::default()
                    },
                    first
                ),
                "{row:?}: the first restart proves both records and only removes the open one"
            );
            let second = Trail {
                open_proved: false,
                held_proved: true,
                open_unlinked: false,
                open_changed: false,
                private_looks: 0,
                source_looks: 0,
            };
            assert_eq!(
                found[1],
                (
                    Summary {
                        held,
                        ..Summary::default()
                    },
                    second
                ),
                "{row:?}: the second restart finds the debt alone"
            );
        } else {
            let fails = [Fail::barrier("moves-held")];
            let found = move_kill_tests::restarts(
                &tree.config,
                tree.root.path(),
                &fails,
                |workspace, nth| {
                    let first = summary(&workspace.replay_moves().unwrap());
                    let both = (
                        open_bytes(&tree, &id).is_some(),
                        envelope(&tree, &id).is_some(),
                    );
                    let again = (nth == 0).then(|| summary(&workspace.replay_moves().unwrap()));
                    (first, both, again)
                },
            );
            let uncommitted = Summary {
                pending: vec![(id.clone(), PendingCause::HoldUncommitted, None)],
                ..Summary::default()
            };
            let proved = Summary {
                held: held.clone(),
                ..Summary::default()
            };
            assert_eq!(
                found[0],
                (uncommitted, (true, true), Some(proved)),
                "{row:?}: the first restart cannot prove the debt and holds nothing, both records \
                 stay, and a second replay proves it and removes the open record"
            );
            let alone = Summary {
                held,
                ..Summary::default()
            };
            assert_eq!(
                found[1],
                (alone, (false, true), None),
                "{row:?}: the second restart finds the debt alone"
            );
        }
        assert_eq!(snapshot(&tree.disk(FILE)), source, "{row:?}: the source");
        for (path, was) in &occupants {
            assert_eq!(&snapshot(&tree.disk(path)), was, "{row:?}: {path} is kept");
        }
    }
    assert_eq!(
        move_kill_tests::spawned() - before,
        children(&rows, &picked),
        "the children of the rows this run takes"
    );
}

/// A reservation whose open record cannot be proved durable decides
/// nothing: with the barrier of `moves` failing once, the move is pending,
/// its placeholder and its open record as found and no envelope written,
/// and the next restart owes the placeholder and removes the open record.
/// A reservation whose private names' folder cannot be synced decides
/// nothing either: with the sync of the source's folder failing once, the
/// move is pending, unobserved, and the next restart restores it. Nor does
/// one whose private name, found empty, holds an entry when it is looked at
/// again after its folder's sync: the move is pending, unobserved, with no
/// envelope written, and the entry is kept.
#[cfg(unix)]
#[test]
fn replay_decides_nothing_from_an_open_whose_barrier_fails() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "replay_decides_nothing_from_an_open_whose_barrier_fails",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }

    let rows = [
        Row {
            spare: false,
            cut: tree_at(Point::PlaceholderCheck),
            plant: &[],
            replay: None,
        },
        Row {
            spare: false,
            cut: tree_at(Point::PlaceholderCreate),
            plant: &[],
            replay: None,
        },
    ];
    let picked = move_kill_tests::rows(rows.len());
    assert_eq!(picked.len(), move_kill_tests::row_count(rows.len()));
    let before = move_kill_tests::spawned();
    for index in &picked {
        let row = &rows[*index];
        let (tree, names) = killed(&test, row);
        let _volume = move_hooks::volume(&tree.key);
        let id = names.id.clone();
        let open = open_bytes(&tree, &id);
        let placeholder = snapshot(&tree.disk(&names.private));
        let (fails, cause) = if *index == 0 {
            ([Fail::barrier("moves")], PendingCause::Unproved)
        } else {
            let parent = Fail {
                scope: Scope::Tree,
                item: "notes".to_string(),
                point: Point::PrivateRemoveSync,
            };
            ([parent], PendingCause::Unobserved)
        };
        let found =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &fails, |workspace, _| {
                let replay = summary(&workspace.replay_moves().unwrap());
                let left = (open_bytes(&tree, &id), envelope(&tree, &id).is_some());
                (replay, left, snapshot(&tree.disk(&names.private)))
            });
        let nothing = Summary {
            pending: vec![(id.clone(), cause, None)],
            ..Summary::default()
        };
        assert_eq!(
            found[0],
            (nothing, (open.clone(), false), placeholder.clone()),
            "{row:?}: the first restart decides nothing and leaves everything as found"
        );
        let owed = row.occupied(&names);
        let held = if owed.is_empty() {
            vec![]
        } else {
            vec![(id.clone(), vec![], owed)]
        };
        let restored = Summary {
            restored: vec![(id.clone(), FILE.to_string(), MOVED.to_string())],
            held,
            ..Summary::default()
        };
        let envelope_written = *index == 0;
        assert_eq!(
            found[1],
            (restored, (None, envelope_written), placeholder),
            "{row:?}: the second restart restores the move, the placeholder owed and kept"
        );
    }
    assert_eq!(
        move_kill_tests::spawned() - before,
        children(&rows, &picked),
        "the children of the rows this run takes"
    );

    // Another program makes a file at the private name the first look
    // found empty, before the sync of its folder.
    let f = fixture();
    drop(uncertain(&f, MOVED));
    let names = names(&f.tree, MOVED);
    let id = names.id.clone();
    let private = f.tree.disk(&names.private);
    let made = format!("another program's {}\n", names.private);
    let making = {
        let (scope, private, made) = (f.tree.key.clone(), private.clone(), made.clone());
        move_hooks::observe(move |reached| {
            if reached.scope == scope
                && reached.point == Point::PrivateRemoveSync
                && reached.item == "notes"
            {
                std::fs::write(&private, &made)?;
            }
            Ok(())
        })
    };
    let (open, stored, tree) = (
        open_bytes(&f.tree, &id),
        records(&f.tree),
        user_tree(&f.tree),
    );
    assert_eq!(snapshot(&private), None, "the private name holds nothing");
    let replay = f.workspace.replay_moves().unwrap();
    drop(making);
    assert_eq!(
        summary(&replay),
        Summary {
            pending: vec![(id.clone(), PendingCause::Unobserved, None)],
            ..Summary::default()
        },
        "a private name that holds an entry at its second look: nothing is decided"
    );
    assert_eq!(
        (open_bytes(&f.tree, &id), records(&f.tree)),
        (open, stored),
        "the open record stays and no envelope is written"
    );
    let others = user_tree(&f.tree).into_iter();
    let others: Entries = others.filter(|(rel, _)| *rel != names.private).collect();
    assert_eq!(
        (others, std::fs::read(&private).ok()),
        (tree, Some(made.into_bytes())),
        "the file made at the private name is kept, and nothing else in the tree changed"
    );
}

/// A move a value of this process owns is left alone by a replay, which
/// reports its id and reads nothing into a decision about it; once the
/// value is dropped, the next replay takes it: a reservation with nothing
/// at its private names and its source intact is restored.
#[cfg(unix)]
#[test]
fn a_replay_pass_leaves_a_live_move_alone_and_takes_it_once_released() {
    let f = fixture();
    let sealed = uncertain(&f, MOVED);
    let id = sealed.intent_id().to_string();
    let open = open_bytes(&f.tree, &id);
    assert!(
        open.is_some(),
        "the reservation's open record is at its name"
    );
    let files = |tree: &Tree| {
        let (moves, held) = (tree.store.join("moves"), tree.store.join("moves-held"));
        (listed(&moves), listed(&held))
    };
    let stored = files(&f.tree);

    let alive = f.workspace.replay_moves().unwrap();
    assert_eq!(
        summary(&alive),
        Summary {
            live: vec![id.clone()],
            ..Summary::default()
        },
        "the move its value owns is reported live and in no other list"
    );
    assert_eq!(
        (open_bytes(&f.tree, &id), files(&f.tree)),
        (open, stored),
        "nothing of the live move changed"
    );

    drop(sealed);
    let released = f.workspace.replay_moves().unwrap();
    assert_eq!(
        summary(&released),
        Summary {
            restored: vec![(id, FILE.to_string(), MOVED.to_string())],
            ..Summary::default()
        },
        "the released move is restored"
    );
    assert_eq!(files(&f.tree), (vec![], vec![]), "no record is left");
    let source = snapshot(&f.tree.disk(FILE)).and_then(|(_, _, bytes)| bytes);
    assert_eq!(source, Some(TEXT.as_bytes().to_vec()), "the source");
}

/// A reservation whose source is replaced by another file, or is gone, is
/// held: its envelope holds every path the move carries, pending, and owes
/// the private name that holds an entry, and the pass that wrote it reports
/// it held and nothing restored. An error at the source's observation, at
/// the look at the probe name, at the sync of the intact source's folder
/// on the way to the root, and at the read of the root's volume, leaves the
/// open record, writes no envelope, changes nothing in the tree, and
/// reports the move pending, unobserved, with the probe name where its
/// look is the cause. The same holds for a probe name whose folder was
/// replaced by another or removed, reported in another parent with the
/// probe name, and for a root read on another volume, reported in another
/// parent with no private name.
#[cfg(unix)]
#[test]
fn a_reservation_restores_only_a_proved_intact_source() {
    for missing in [false, true] {
        let f = fixture();
        drop(uncertain(&f, MOVED));
        let names = names(&f.tree, MOVED);
        plant(&f.tree, &names, &[PrivateRole::PrivateLeaf]);
        let source = f.tree.disk(FILE);
        if missing {
            std::fs::remove_file(&source).unwrap();
        } else {
            // Written beside it and renamed over it, so that it is another
            // file whatever the volume does with a number it freed.
            let other = f.tree.disk("notes/other.md");
            std::fs::write(&other, "another program's file\n").unwrap();
            std::fs::rename(&other, &source).unwrap();
        }
        let left = snapshot(&source);
        let id = names.id.clone();

        let replay = f.workspace.replay_moves().unwrap();
        let paths = vec![(FILE.to_string(), MOVED.to_string(), HeldPhase::Pending)];
        let owed = vec![(names.private.clone(), PrivateRole::PrivateLeaf)];
        assert_eq!(
            summary(&replay),
            Summary {
                held: vec![(id.clone(), paths, owed)],
                ..Summary::default()
            },
            "a source {}: the move is held with its path pending and the private name owed",
            if missing { "gone" } else { "replaced" }
        );
        let spelled = (
            vec![(FILE.to_string(), "pending".to_string())],
            vec![(names.private.clone(), "private_leaf".to_string())],
        );
        assert_eq!(
            (
                open_bytes(&f.tree, &id),
                envelope(&f.tree, &id),
                snapshot(&source)
            ),
            (None, Some(spelled), left),
            "the envelope is written, the open record gone, and the source as found"
        );
    }

    for undecided in Undecided::ALL {
        let f = fixture();
        drop(uncertain(&f, MOVED));
        let names = names(&f.tree, MOVED);
        plant(&f.tree, &names, &[PrivateRole::PrivateLeaf]);
        let id = names.id.clone();
        let (armed, cause, private) = undecided.arm(&f, &names);
        let (open, stored, tree) = (
            open_bytes(&f.tree, &id),
            records(&f.tree),
            user_tree(&f.tree),
        );
        let replay = f.workspace.replay_moves().unwrap();
        drop(armed);
        assert_eq!(
            summary(&replay),
            Summary {
                pending: vec![(id.clone(), cause, private)],
                ..Summary::default()
            },
            "{undecided:?}: nothing is decided"
        );
        assert_eq!(
            (open_bytes(&f.tree, &id), records(&f.tree)),
            (open, stored),
            "{undecided:?}: the open record stays and no envelope is written"
        );
        assert_eq!(
            user_tree(&f.tree),
            tree,
            "{undecided:?}: nothing in the tree changed"
        );
    }
}

/// What keeps a reservation's pass from deciding, in the reservation
/// test: an error at the look at its source, at the look at its probe
/// name, or before the sync of its source's folder on the way to the root;
/// the probe name's folder renamed aside and another made at its name, or
/// removed; the workspace root read on another volume, or its volume not
/// read.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Undecided {
    SourceLookFails,
    ProbeLookFails,
    SourceFolderSyncFails,
    ProbeFolderReplaced,
    ProbeFolderRemoved,
    RootOnAnotherVolume,
    RootVolumeUnread,
}

/// The guard of what a test armed, where it armed anything: what it armed
/// lasts until the guard drops.
#[cfg(unix)]
type Armed = Option<Box<dyn std::any::Any>>;

#[cfg(unix)]
impl Undecided {
    const ALL: [Self; 7] = [
        Self::SourceLookFails,
        Self::ProbeLookFails,
        Self::SourceFolderSyncFails,
        Self::ProbeFolderReplaced,
        Self::ProbeFolderRemoved,
        Self::RootOnAnotherVolume,
        Self::RootVolumeUnread,
    ];

    /// Make this happen to the fixture `f`, whose one move has the private
    /// names `names`, before its next pass: what was armed, kept alive
    /// through the pass, and the cause and the private name the pass is to
    /// report the move pending with.
    fn arm(self, f: &Fixture, names: &Names) -> (Armed, PendingCause, Option<String>) {
        use PendingCause::{OtherParent, Unobserved};
        let failing = |item: &str, point: Point| -> Armed {
            Some(Box::new(move_hooks::fail_at(&f.tree.key, item, point, 1)))
        };
        let probe = Some(names.probe.clone());
        match self {
            Self::SourceLookFails => (failing(FILE, Point::ReplaySourceLook), Unobserved, None),
            Self::ProbeLookFails => (failing(&names.probe, Point::PrivateLook), Unobserved, probe),
            Self::SourceFolderSyncFails => (failing("notes", Point::VisibleSync), Unobserved, None),
            Self::ProbeFolderReplaced => {
                std::fs::rename(f.tree.disk("archive"), f.tree.disk("aside")).unwrap();
                std::fs::create_dir(f.tree.disk("archive")).unwrap();
                (None, OtherParent, probe)
            }
            Self::ProbeFolderRemoved => {
                std::fs::remove_dir(f.tree.disk("archive")).unwrap();
                (None, OtherParent, probe)
            }
            Self::RootOnAnotherVolume => {
                let other = elsewhere(root_domain(&f.tree));
                let fed = move_hooks::feed_domain(&f.tree.key, "", other);
                (Some(Box::new(fed)), OtherParent, None)
            }
            Self::RootVolumeUnread => (failing("", Point::DomainRead), Unobserved, None),
        }
    }
}

/// A move restored with a debt for two of its private names never fences
/// its source again: once the source is edited, the next restart leaves
/// the edited bytes, holds no path and reports nothing of the source, and
/// still owes the two names; clearing one of them leaves the other owed.
/// The same holds for a change of case, whose spare is one of the two.
#[cfg(unix)]
#[test]
fn released_work_never_returns_after_a_second_restart() {
    use PrivateRole::{CaseSpare, PrivateLeaf, ProbeLeaf};
    for spare in [false, true] {
        let f = fixture();
        let to = if spare { CASED } else { MOVED };
        let sealed = if spare {
            let _fed = move_hooks::feed_case_only(&f.tree.key, FILE);
            uncertain(&f, to)
        } else {
            uncertain(&f, to)
        };
        drop(sealed);
        let names = names(&f.tree, to);
        let cleared = if spare { CaseSpare } else { ProbeLeaf };
        plant(&f.tree, &names, &[PrivateLeaf, cleared]);
        let id = names.id.clone();
        let all = names.all().into_iter();
        let owed: Vec<_> = all
            .filter(|(_, role)| [PrivateLeaf, cleared].contains(role))
            .collect();
        let restored = f.workspace.replay_moves().unwrap();
        assert_eq!(
            summary(&restored),
            Summary {
                restored: vec![(id.clone(), FILE.to_string(), to.to_string())],
                held: vec![(id.clone(), vec![], owed.clone())],
                ..Summary::default()
            },
            "the reservation to {to} is restored with its debt"
        );

        std::fs::write(f.tree.disk(FILE), "edited\n").unwrap();
        let f = f.restart();
        let replay = f.workspace.replay_moves().unwrap();
        assert_eq!(
            summary(&replay),
            Summary {
                held: vec![(id.clone(), vec![], owed)],
                ..Summary::default()
            },
            "the next restart holds no path of the source and still owes both names"
        );
        assert_eq!(
            std::fs::read(f.tree.disk(FILE)).unwrap(),
            b"edited\n",
            "the edited source is left as it is"
        );

        let held = replay.held.iter().find(|held| held.intent_id() == id);
        let held = held.expect("the envelope, asserted above");
        let store = f.workspace.move_store().unwrap();
        let after = store.clear_private_debt(held, names.of(cleared));
        assert!(matches!(after, Outcome::Done(_)), "{after:?}");
        assert_eq!(
            envelope(&f.tree, &id),
            Some((
                vec![],
                vec![(names.private.clone(), "private_leaf".to_string())]
            )),
            "clearing {} leaves the private name owed",
            names.of(cleared)
        );
    }
}

/// A pass decides from what it read while it owned the move, never from
/// its first read: a seal held at its placeholder's create, its open record
/// a durable reservation, is let go between the pass's first read and its
/// ownership, and runs to its end, its placeholder witnessed. The pass then
/// owns the move, reads the witnessed record, and proves and decides from
/// that one: a witnessed open record is no reservation, so its placeholder,
/// proved by the number the record witnesses, is removed and its source,
/// which holds the entry, decides, and no envelope is written. Both a
/// document with history and a plain file are restored. A record
/// whose name holds bytes that are no record when the pass reads it again
/// leaves the move pending, unproved, named by the paths the first read
/// found, with the file as it is and nothing written.
#[cfg(unix)]
#[test]
fn a_pass_decides_only_from_what_it_read_while_it_owned_the_intent() {
    // A move of a document with its history, and one of a file with no
    // editor state.
    decided_from_what_it_owned(true);
    decided_from_what_it_owned(false);

    // The record's name holds bytes that are no record when the pass reads
    // it again under its ownership.
    let f = fixture();
    drop(uncertain(&f, MOVED));
    let id = names(&f.tree, MOVED).id;
    let record = f.tree.store.join(format!("moves/{id}.json"));
    let spoilt = b"no record\n".to_vec();
    let spoiling = {
        let (scope, record, spoilt) = (f.tree.key.clone(), record.clone(), spoilt.clone());
        move_hooks::observe(move |reached| {
            if reached.scope == scope && reached.point == Point::ReplayScanned {
                std::fs::write(&record, &spoilt)?;
            }
            Ok(())
        })
    };
    let (stored, tree) = (records(&f.tree), user_tree(&f.tree));
    let replay = f.workspace.replay_moves().unwrap();
    drop(spoiling);
    let paths = replay.pending.iter().map(|pending| {
        let (src, dst) = (pending.src().to_string(), pending.dst().to_string());
        (pending.intent_id().to_string(), src, dst)
    });
    assert_eq!(
        (summary(&replay), paths.collect::<Vec<_>>()),
        (
            Summary {
                pending: vec![(id.clone(), PendingCause::Unproved, None)],
                ..Summary::default()
            },
            vec![(id.clone(), FILE.to_string(), MOVED.to_string())]
        ),
        "a record that is no record when it is read again: the move is pending, unproved, by \
         the paths the first read found"
    );
    assert_eq!(
        (records(&f.tree), std::fs::read(&record).ok()),
        (stored, Some(spoilt)),
        "the file is left as it is and no envelope is written"
    );
    assert_eq!(user_tree(&f.tree), tree, "nothing in the tree changed");
}

/// The seal and the pass of
/// [`a_pass_decides_only_from_what_it_read_while_it_owned_the_intent`] for
/// a move of the fixture's file to `archive/a.md`, as a document with its
/// history where `history` says so, and as a file with no editor state
/// otherwise.
#[cfg(unix)]
fn decided_from_what_it_owned(history: bool) {
    let f = fixture();
    let plan = planned(&f.workspace, MOVED);
    let manifest = if history {
        carrying(MOVED)
    } else {
        MoveManifest::default()
    };
    let evidence = plan.read_sources(&f.workspace, manifest).unwrap();
    let root = f.tree.key.clone();

    // The seal waits before its placeholder's create until it is let go.
    let (at_create, created) = mpsc::channel::<()>();
    let (go, let_go) = mpsc::channel::<()>();
    let (at_create, let_go) = (Mutex::new(at_create), Mutex::new(let_go));
    let scope = root.clone();
    let _held = move_hooks::observe(move |reached| {
        if reached.scope != scope || reached.point != Point::PlaceholderCreate {
            return Ok(());
        }
        let _ = at_create.lock().unwrap().send(());
        match let_go.lock().unwrap().recv_timeout(BOUND) {
            Ok(()) => Ok(()),
            Err(waited) => Err(io::Error::other(format!(
                "the seal was not let go: {waited}"
            ))),
        }
    });

    std::thread::scope(|threads| {
        let (ended, seal_ended) = mpsc::channel();
        let (workspace, tree) = (&f.workspace, &f.tree);
        let sealing = threads.spawn(move || {
            let sealed = plan.seal(workspace, evidence);
            let answer = match &sealed {
                Ok(sealed) => Ok(sealed.intent_id().to_string()),
                Err(fault) => Err(format!("{fault:?}")),
            };
            let written = answer.as_ref().ok().and_then(|id| open_bytes(tree, id));
            drop(sealed);
            let _ = ended.send((answer, written));
        });
        assert_eq!(
            created.recv_timeout(BOUND),
            Ok(()),
            "the seal reached its placeholder's create"
        );
        let named = names(&f.tree, MOVED);
        let id = named.id.clone();
        let reservation = open_bytes(&f.tree, &id);

        // Between the pass's first read and its ownership the seal runs to
        // its end and drops its value.
        let (go, seal_ended) = (Mutex::new(go), Mutex::new(seal_ended));
        let between = Arc::new(Mutex::new(None));
        let (scope, seen) = (root.clone(), Arc::clone(&between));
        let observing = move_hooks::observe(move |reached| {
            if reached.scope == scope && reached.point == Point::ReplayScanned {
                let _ = go.lock().unwrap().send(());
                let waited = seal_ended.lock().unwrap().recv_timeout(BOUND);
                *seen.lock().unwrap() = Some(waited);
            }
            Ok(())
        });
        let replay = f.workspace.replay_moves().unwrap();
        drop(observing);
        sealing.join().unwrap();
        let between = between.lock().unwrap().take();
        let Some(Ok((sealed, witnessed))) = between else {
            panic!("the seal did not end between the pass's two reads: {between:?}");
        };
        assert_eq!(sealed, Ok(id.clone()), "the seal ran to its end");

        let (decided, record) = (restored(&id, FILE, MOVED), None);
        assert_eq!(
            summary(&replay),
            decided,
            "history {history}: the pass decides from the witnessed record it read while it \
             owned the move"
        );
        assert_ne!(
            witnessed, reservation,
            "history {history}: the seal witnessed its placeholder"
        );
        let placeholder = snapshot(&f.tree.disk(&named.private));
        assert_eq!(
            (
                open_bytes(&f.tree, &id),
                envelope(&f.tree, &id),
                placeholder
            ),
            (record, None, None),
            "history {history}: the record the seal last wrote, or none, no envelope written, \
             and the placeholder removed"
        );
    });
}

/// A reservation is restored only once its open record is gone: with the
/// removal of the open record failing, the pass that writes the envelope
/// reports it held and the move pending with its open record kept, and
/// restores nothing; the next pass, with the same failure, keeps both
/// records and reports them the same way; and a pass with no failure
/// removes the open record, reports the envelope held and restores
/// nothing again.
#[cfg(unix)]
#[test]
fn a_reservation_is_restored_only_once_its_open_record_is_gone() {
    let f = fixture();
    drop(uncertain(&f, MOVED));
    let names = names(&f.tree, MOVED);
    plant(&f.tree, &names, &[PrivateRole::PrivateLeaf]);
    let id = names.id.clone();
    let (open, tree) = (open_bytes(&f.tree, &id), user_tree(&f.tree));
    let held = vec![(
        id.clone(),
        vec![],
        vec![(names.private.clone(), PrivateRole::PrivateLeaf)],
    )];
    let owed = Some((
        vec![],
        vec![(names.private.clone(), "private_leaf".to_string())],
    ));
    let (name, record) = (format!("{id}.json"), format!("moves/{id}.json"));
    for pass in ["the pass that writes the envelope", "the next pass"] {
        let failing = move_hooks::fail_at(&f.tree.store, &record, Point::Store(Stage::Unlink), 1);
        let replay = f.workspace.replay_moves().unwrap();
        drop(failing);
        assert_eq!(
            summary(&replay),
            Summary {
                held: held.clone(),
                pending: vec![(id.clone(), PendingCause::OpenKept, None)],
                ..Summary::default()
            },
            "{pass}: the envelope is held, the open record kept, and nothing restored"
        );
        assert_eq!(
            (
                records(&f.tree),
                open_bytes(&f.tree, &id),
                envelope(&f.tree, &id)
            ),
            (
                (vec![name.clone()], vec![name.clone()]),
                open.clone(),
                owed.clone()
            ),
            "{pass}: the open record and the envelope"
        );
        assert_eq!(
            user_tree(&f.tree),
            tree,
            "{pass}: nothing in the tree changed"
        );
    }

    let replay = f.workspace.replay_moves().unwrap();
    assert_eq!(
        summary(&replay),
        Summary {
            held,
            ..Summary::default()
        },
        "a pass with no failure removes the open record and restores nothing again"
    );
    assert_eq!(
        (records(&f.tree), envelope(&f.tree, &id)),
        ((vec![], vec![name]), owed),
        "the envelope alone is left"
    );
    assert_eq!(user_tree(&f.tree), tree, "nothing in the tree changed");
}

/// An open record that witnessed what its seal made at its spare, and the
/// open record of a folder's move, are no reservation, whatever else they
/// hold: a pass settles each from what its names hold, and writes no
/// envelope owing what a private name holds. The folder's move, its entry
/// at its source and its record naming nothing of the editor store, is
/// restored, its open record gone and nothing in the tree changed. The
/// change of case has the placeholder at its spare, proved by the number
/// its record witnesses there, removed, and is restored too.
#[cfg(unix)]
#[test]
fn an_open_record_that_witnessed_its_spare_or_moves_a_folder_is_no_reservation() {
    for folder in [false, true] {
        let f = fixture();
        // The feed that makes the move a change of case alone holds
        // through its seal and the replay.
        let _fed = (!folder).then(|| move_hooks::feed_case_only(&f.tree.key, FILE));
        let sealed = if folder {
            seal_folder(&f.workspace)
        } else {
            seal(&f.workspace, CASED)
        };
        let sealed = sealed.unwrap_or_else(|fault| panic!("a folder {folder}: {fault:?}"));
        let id = sealed.intent_id().to_string();
        drop(sealed);
        let open = open_bytes(&f.tree, &id);
        let record: serde_json::Value = serde_json::from_slice(open.as_deref().unwrap()).unwrap();
        let shape = (
            record["kind"].as_str(),
            record["placeholder"].is_null(),
            record["case_spare"]["witness"].is_null(),
        );
        let sealed_as = if folder {
            (Some("dir"), true, true)
        } else {
            (Some("file"), true, false)
        };
        assert_eq!(
            shape, sealed_as,
            "a folder {folder}: the record's kind, no placeholder, and its spare's witness"
        );
        let tree = user_tree(&f.tree);
        let spare = record["case_spare"]["leaf"].as_str();
        let spare = spare.map(|leaf| format!("notes/{leaf}"));

        let replay = f.workspace.replay_moves().unwrap();
        let (decided, left, kept) = if folder {
            let restored = vec![(id.clone(), "notes".to_string(), "archive/notes".to_string())];
            let decided = Summary {
                restored,
                ..Summary::default()
            };
            (decided, (None, (vec![], vec![])), tree)
        } else {
            let decided = restored(&id, FILE, CASED);
            let kept = tree.into_iter();
            let kept = kept.filter(|(rel, _)| Some(rel) != spare.as_ref());
            (decided, (None, (vec![], vec![])), kept.collect())
        };
        assert_eq!(
            summary(&replay),
            decided,
            "a folder {folder}: the move is settled from what its names hold"
        );
        assert_eq!(
            (open_bytes(&f.tree, &id), records(&f.tree)),
            left,
            "a folder {folder}: the open record, and no envelope written"
        );
        assert_eq!(
            user_tree(&f.tree),
            kept,
            "a folder {folder}: the tree as it was, the spare's placeholder removed"
        );
    }
}

/// A done move is reported completed by a pass, and its done record is
/// kept while its keeping time runs; a done record whose barrier fails
/// decides nothing: the move is pending, its completion uncertain, and the
/// record is kept as well.
#[cfg(unix)]
#[test]
fn a_done_move_is_reported_and_its_record_kept_while_it_is_kept() {
    let f = fixture();
    let id = committed(&f.workspace, MOVED);
    let done = open_bytes(&f.tree, &id);
    let record: serde_json::Value = serde_json::from_slice(done.as_deref().unwrap()).unwrap();
    assert_eq!(record["state"], "Done", "the move's record is done");
    let (stored, tree) = (records(&f.tree), user_tree(&f.tree));
    assert_eq!(
        stored,
        (vec![format!("{id}.json")], vec![]),
        "the done record alone"
    );
    for barrier_fails in [false, true] {
        let failing = barrier_fails.then(|| {
            let point = Point::Store(Stage::ProveDirSync);
            move_hooks::fail_at(&f.tree.store, "moves", point, 1)
        });
        let replay = f.workspace.replay_moves().unwrap();
        drop(failing);
        let reported = if barrier_fails {
            Summary {
                pending: vec![(id.clone(), PendingCause::DoneUncertain, None)],
                ..Summary::default()
            }
        } else {
            Summary {
                completed: vec![id.clone()],
                ..Summary::default()
            }
        };
        assert_eq!(
            summary(&replay),
            reported,
            "the barrier fails {barrier_fails}: what the pass reports"
        );
        assert_eq!(
            (open_bytes(&f.tree, &id), records(&f.tree)),
            (done.clone(), stored.clone()),
            "the barrier fails {barrier_fails}: the done record is kept"
        );
        assert_eq!(
            user_tree(&f.tree),
            tree,
            "the barrier fails {barrier_fails}: nothing in the tree changed"
        );
    }
}

/// The paths a held envelope of a move holds where nothing is decided for
/// them are every history the move carries, then every drawing whose
/// scene it carries, each pending at the path the move gives it: as the
/// store reads a golden record that carries one of each.
#[cfg(unix)]
#[test]
fn every_history_and_scene_a_move_carries_is_held_pending() {
    let f = fixture();
    let moves = f.tree.store.join("moves");
    std::fs::create_dir_all(&moves).unwrap();
    std::fs::write(moves.join(format!("{OPEN_EXT4_ID}.json")), OPEN_EXT4).unwrap();
    let scan = f.workspace.move_store().unwrap().scan();
    let read = scan.opens.iter().map(|open| {
        let id = open.intent_id().to_string();
        (id, open.pending_paths())
    });
    let pending = |path: &str, new_path: &str| HeldPath {
        path: path.to_string(),
        new_path: new_path.to_string(),
        phase: HeldPhase::Pending,
        draft: None,
    };
    assert_eq!(
        (scan.unreadable.clone(), read.collect::<Vec<_>>()),
        (
            vec![],
            vec![(
                OPEN_EXT4_ID.to_string(),
                vec![
                    pending("notes/a.md", "archive/a.md"),
                    pending("notes/b.excalidraw", "archive/b.excalidraw")
                ]
            )]
        ),
        "the history's document and the drawing are held pending"
    );
}

/// A held decision is made once and made durable before the open record
/// goes: a document's move killed once it was published, the source's name
/// then given another program's file, has its entry at its destination and
/// another entry at its source, which shows neither name alone holding the
/// entry. The first restart holds the move: its envelope, holding the
/// document's path, pending, is written and reaches its durable end before
/// the open record's removal begins. The second restart finds the envelope
/// alone and reports it held. The same move's replay killed once its
/// envelope is durable and before its open record's removal leaves the two
/// side by side: an envelope of other paths for the move is then refused,
/// the first keeping its bytes, and the next pass removes the open record
/// and reports the first envelope held.
#[test]
fn a_held_decision_is_created_once_and_synced_before_the_open_goes() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "a_held_decision_is_created_once_and_synced_before_the_open_goes",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }

    let before = move_kill_tests::spawned();
    let (tree, id, dispatch) = killed_move(&test, "document", &tree_at(Point::Published));
    assert_eq!(
        dispatch,
        ["Stable", "Native"],
        "the class of the move, and its leg"
    );
    let _volume = move_hooks::volume(&tree.key);
    let other = "another program's file\n";
    std::fs::write(tree.disk(FILE), other).unwrap();
    let (envelope, record) = (format!("moves-held/{id}.json"), format!("moves/{id}.json"));

    let found = move_kill_tests::restarts(&tree.config, tree.root.path(), &[], |workspace, _| {
        let log = move_hooks::log(&[workspace.root(), tree.store.as_path()]);
        let replay = workspace.replay_moves().unwrap();
        let entries = log.entries();
        drop(log);
        let steps: Vec<(Point, String)> = entries
            .into_iter()
            .filter(|(point, item)| {
                let new = matches!(
                    point,
                    Point::Store(
                        Stage::NewTempSync
                            | Stage::NewPublish
                            | Stage::NewDirSync
                            | Stage::NewClimbSync
                            | Stage::NewEnd
                    ) | Point::Durable(Transition::Held)
                );
                let removal = *point == Point::Store(Stage::DropReread);
                (new && *item == envelope) || (removal && *item == record)
            })
            .collect();
        (summary(&replay), steps, records(&tree))
    });

    let holding = |id: &str| Summary {
        held: vec![(
            id.to_string(),
            vec![(FILE.to_string(), MOVED.to_string(), HeldPhase::Pending)],
            vec![],
        )],
        ..Summary::default()
    };
    let name = format!("{id}.json");
    let step = |stage: Stage| (Point::Store(stage), envelope.clone());
    assert_eq!(
        found[0],
        (
            holding(&id),
            vec![
                step(Stage::NewTempSync),
                step(Stage::NewPublish),
                step(Stage::NewDirSync),
                step(Stage::NewClimbSync),
                step(Stage::NewEnd),
                (Point::Durable(Transition::Held), envelope.clone()),
                (Point::Store(Stage::DropReread), record.clone()),
            ],
            (vec![], vec![name.clone()]),
        ),
        "the first restart holds the move: the envelope is durable before the open record's \
         removal begins"
    );
    assert_eq!(
        found[1],
        (holding(&id), vec![], (vec![], vec![name])),
        "the second restart finds the envelope alone and reports it held"
    );
    let at = |tree: &Tree, rel: &str| std::fs::read(tree.disk(rel)).ok();
    let kept = (
        Some(other.as_bytes().to_vec()),
        Some(TEXT.as_bytes().to_vec()),
    );
    assert_eq!(
        (at(&tree, FILE), at(&tree, MOVED)),
        kept,
        "the other program's file at the source and the entry at the destination are kept"
    );

    // The same move, its replay killed once the envelope is durable and
    // before the open record's removal begins: the two records stand side
    // by side.
    let (tree, id, dispatch) = killed_move(&test, "document", &tree_at(Point::Published));
    assert_eq!(
        dispatch,
        ["Stable", "Native"],
        "the move the replay is killed in: its class, and its leg"
    );
    let _volume = move_hooks::volume(&tree.key);
    std::fs::write(tree.disk(FILE), other).unwrap();
    let opened = open_bytes(&tree, &id);
    let removal = store_at(Point::Store(Stage::DropReread));
    let killed = move_kill_tests::kill(&test, "replay", &removal, &tree.config, tree.root.path());
    let envelope = tree.store.join(format!("moves-held/{id}.json"));
    let written = std::fs::read(&envelope).ok();
    let name = format!("{id}.json");
    assert_eq!(
        (
            killed.dispatch,
            records(&tree),
            open_bytes(&tree, &id),
            written.is_some()
        ),
        (
            vec![],
            (vec![name.clone()], vec![name.clone()]),
            opened.clone(),
            true
        ),
        "the replay killed at its open record's removal leaves the envelope beside the open record"
    );

    // While the open record stands, an envelope of other paths for the
    // move is refused, and the first keeps its bytes.
    let library = Library::open_at(tree.config.clone()).unwrap();
    let workspace = open(&library, tree.root.path());
    let store = workspace.move_store().unwrap();
    let elsewhere: &[HeldPath] = &[];
    let refused: Vec<String> = store
        .scan()
        .opens
        .iter()
        .map(|open| match store.hold(open, elsewhere, &[]) {
            Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None,
            }) => "NotDone(WriteConflict)".to_string(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        (
            refused,
            std::fs::read(&envelope).ok(),
            open_bytes(&tree, &id)
        ),
        (
            vec!["NotDone(WriteConflict)".to_string()],
            written.clone(),
            opened
        ),
        "an envelope of other paths is refused while the open record stands, the first keeping \
         its bytes"
    );

    let replay = workspace.replay_moves().unwrap();
    assert_eq!(
        (
            summary(&replay),
            records(&tree),
            std::fs::read(&envelope).ok(),
            (at(&tree, FILE), at(&tree, MOVED))
        ),
        (holding(&id), (vec![], vec![name]), written, kept),
        "the next pass removes the open record and reports the first envelope held, the tree \
         as it was"
    );
    assert_eq!(
        move_kill_tests::spawned() - before,
        3,
        "the three children this test starts"
    );
}

#[test]
fn a_proved_hold_decides_even_when_the_matching_open_fails_its_barrier() {
    let tree = tree();
    let library = Library::open_at(tree.config.clone()).unwrap();
    let workspace = open(&library, tree.root.path());
    let _volume = move_hooks::volume(&tree.key);
    let plan = planned(&workspace, MOVED);
    let evidence = plan
        .read_sources(&workspace, MoveManifest::default())
        .unwrap();
    let sealed = plan.seal(&workspace, evidence).unwrap();
    let id = sealed.intent_id().to_owned();
    drop(workspace.publish_move(sealed).unwrap());
    let store = workspace.move_store().unwrap();
    let open = store.scan().opens.pop().unwrap();
    store.hold(&open, &[], &[]).into_result().unwrap();

    let point = Point::Store(Stage::ProveDirSync);
    let log = move_hooks::log(&[&tree.store]);
    let _failed = move_hooks::fail_at(&tree.store, "moves", point, 1);
    let replay = workspace.replay_moves().unwrap();
    assert!(log.entries().contains(&(point, "moves".to_owned())));
    assert_eq!(summary(&replay), held_empty(&id));
    assert_eq!(records(&tree), (vec![], vec![format!("{id}.json")]));
}

#[cfg(unix)]
#[test]
fn both_visible_names_holding_the_entry_leave_the_move_held() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "both_visible_names_holding_the_entry_leave_the_move_held",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }
    let (tree, id, dispatch) = killed_move(&test, "file", &tree_at(Point::NativeRename));
    assert_eq!(dispatch, ["Stable"]);
    let _volume = move_hooks::volume(&tree.key);
    std::fs::hard_link(tree.disk(FILE), tree.disk(MOVED)).unwrap();
    let entry = snapshot(&tree.disk(FILE)).unwrap();
    let found = move_kill_tests::restarts(&tree.config, tree.root.path(), &[], |workspace, _| {
        let replay = workspace.replay_moves().unwrap();
        assert_eq!(snapshot(&tree.disk(FILE)).as_ref(), Some(&entry));
        assert_eq!(snapshot(&tree.disk(MOVED)).as_ref(), Some(&entry));
        (summary(&replay), records(&tree))
    });
    let held = Summary {
        held: vec![(id.clone(), vec![], vec![])],
        ..Summary::default()
    };
    assert_eq!(found[0], (held, (vec![], vec![format!("{id}.json")])));
    assert_eq!(found[1], (Summary::default(), (vec![], vec![])));
}

/// One change the identity test makes after its kill and before its
/// restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    /// None.
    Nothing,
    /// Every device of the workspace's volume renumbered by one delta.
    Renumbered,
    /// The destination's entry read on another device.
    EntryDevice,
    /// The destination's folder read behind another mount.
    Bind,
    /// The workspace root read in another subvolume.
    Subvolume,
    /// The workspace root read with another filesystem id.
    Fsid,
    /// The root directory replaced by a new one that holds the same
    /// entries.
    Root,
    /// A regular file where the moved folder was.
    FileThere,
    /// For a regular file's move instead of the folder's: the folder of its
    /// probe name read behind another mount and on another device.
    #[cfg(unix)]
    ProbeParent,
    /// For a regular file's move instead of the folder's, whose record
    /// seals its private names: the workspace root read with another
    /// filesystem id.
    #[cfg(unix)]
    SealedFsid,
}

/// Make `change` to the tree after the kill of the move `id`: the feeds
/// that make it, held through both restarts.
fn changed(change: Change, tree: &Tree) -> Vec<move_hooks::Fed> {
    let key = tree.key.as_path();
    let number = |rel: &str| {
        let read = FileNumber::at_path(&tree.disk(rel)).unwrap();
        read.unwrap_or_else(|| panic!("{rel} holds an entry")).0
    };
    match change {
        Change::Nothing => vec![],
        Change::Renumbered => vec![move_hooks::renumber(key, 0x1000)],
        Change::EntryDevice => {
            let other = on_another_device(number(FOLDER_MOVED));
            vec![move_hooks::feed_number(key, FOLDER_MOVED, other)]
        }
        Change::Bind => {
            let other = behind_another_mount(root_domain(tree));
            vec![move_hooks::feed_domain(key, "archive", other)]
        }
        Change::Subvolume => {
            let mut other = root_domain(tree);
            let RawDomain::Linux { subvol, .. } = &mut other else {
                panic!("a subvolume is read only on a volume of the Linux shape: {other:?}");
            };
            *subvol = Some(subvol.map_or(1, |id| id ^ 1));
            vec![move_hooks::feed_domain(key, "", other)]
        }
        Change::Fsid => vec![move_hooks::feed_domain(
            key,
            "",
            elsewhere(root_domain(tree)),
        )],
        Change::Root => {
            replace_root(tree);
            vec![]
        }
        Change::FileThere => {
            std::fs::remove_dir_all(tree.disk(FOLDER_MOVED)).unwrap();
            std::fs::write(tree.disk(FOLDER_MOVED), "a file where the folder was\n").unwrap();
            vec![]
        }
        #[cfg(unix)]
        Change::ProbeParent => {
            let mount = behind_another_mount(root_domain(tree));
            let device = on_another_device(number("archive"));
            vec![
                move_hooks::feed_domain(key, "archive", mount),
                move_hooks::feed_number(key, "archive", device),
            ]
        }
        #[cfg(unix)]
        Change::SealedFsid => vec![move_hooks::feed_domain(
            key,
            "",
            elsewhere(root_domain(tree)),
        )],
    }
}

/// A move's identity survives a renumbering of devices that is
/// consistent, and nothing else. A folder's move killed once its rename
/// returned and before any folder was synced is resumed by the first
/// restart, with the replay's own leg, and finished there; the second
/// reports it completed. So it is with every device renumbered. A change
/// that makes the destination another entry than the record witnesses, or
/// the root another root, holds the move instead: the first restart writes
/// an envelope that holds no path, having looked at the source only where
/// the root is the record's, and the second removes that envelope, which
/// holds nothing back; neither resumes the move. A regular file's move
/// killed at the same step, its probe name's folder read behind another
/// mount and on another device, is pending in another parent with that
/// name in both restarts, with no envelope and nothing resumed; with the
/// root read as another root instead, it is pending in another parent with
/// no name and nothing looked at, since a private name its record seals
/// may hold the entry. After the last restart the entry is where a resumed
/// move takes it, at its destination, or else where the kill and the
/// change left it.
#[test]
fn replay_identity_survives_consistent_device_renumbering_only() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "replay_identity_survives_consistent_device_renumbering_only",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }

    let mut changes = vec![
        Change::Nothing,
        Change::Renumbered,
        Change::EntryDevice,
        Change::Bind,
        Change::Fsid,
        Change::Root,
        Change::FileThere,
    ];
    // A subvolume is read on a volume of the Linux shape alone.
    if cfg!(any(target_os = "linux", target_os = "android")) {
        changes.push(Change::Subvolume);
    }
    #[cfg(unix)]
    changes.extend([Change::ProbeParent, Change::SealedFsid]);
    let picked = move_kill_tests::rows(changes.len());
    assert_eq!(picked.len(), move_kill_tests::row_count(changes.len()));
    let before = move_kill_tests::spawned();
    for index in &picked {
        let change = changes[*index];
        let scenario = match change {
            #[cfg(unix)]
            Change::ProbeParent | Change::SealedFsid => "file",
            _ => "folder",
        };
        let at = tree_at(Point::NativeSourceSync);
        let (tree, id, dispatch) = killed_move(&test, scenario, &at);
        assert_eq!(
            dispatch,
            ["Stable", "Native"],
            "{change:?}: the class of the move, and its leg"
        );
        let _volume = move_hooks::volume(&tree.key);
        let open = open_bytes(&tree, &id).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&open).unwrap();
        let subvolume = !record["src_identity"]["subvol"].is_null();
        #[cfg(unix)]
        let probe = (change == Change::ProbeParent).then(|| names(&tree, MOVED).probe);
        let _changed = changed(change, &tree);
        let stands =
            || ["notes", FOLDER, "archive", FOLDER_MOVED].map(|dir| listed(&tree.disk(dir)));
        let left = stands();

        let found =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &[], |workspace, _| {
                let log = move_hooks::log(&[workspace.root()]);
                let (found, finished) = replayed_and_finished(workspace);
                let entries = log.entries();
                let looked = entries
                    .iter()
                    .any(|(point, _)| *point == Point::ReplaySourceLook);
                (found, finished, looked, records(&tree))
            });

        let one = || vec![format!("{id}.json")];
        let expected = match change {
            Change::Nothing | Change::Renumbered => [
                (
                    Summary {
                        resumed: vec![(id.clone(), MoveLeg::Replayed)],
                        ..Summary::default()
                    },
                    vec![format!("{id}: done")],
                    true,
                    (one(), vec![]),
                ),
                (
                    Summary {
                        completed: vec![id.clone()],
                        ..Summary::default()
                    },
                    vec![],
                    false,
                    (one(), vec![]),
                ),
            ],
            #[cfg(unix)]
            Change::ProbeParent | Change::SealedFsid => {
                // Under the record's root the probe name is looked at, in
                // a folder its record does not seal; under another root
                // nothing is.
                let looked = change == Change::ProbeParent;
                let pending = vec![(id.clone(), PendingCause::OtherParent, probe.clone())];
                let kept = || {
                    let pending = pending.clone();
                    (
                        Summary {
                            pending,
                            ..Summary::default()
                        },
                        vec![],
                        looked,
                        (one(), vec![]),
                    )
                };
                [kept(), kept()]
            }
            _ => {
                // The root that is not the record's is judged before
                // anything under it is looked at; on a volume that records
                // no subvolume, another subvolume leaves the root the
                // record's, and the names under it are judged instead.
                let looked = match change {
                    Change::Fsid | Change::Root => false,
                    Change::Subvolume => !subvolume,
                    _ => true,
                };
                [
                    (
                        Summary {
                            held: vec![(id.clone(), vec![], vec![])],
                            ..Summary::default()
                        },
                        vec![],
                        looked,
                        (vec![], one()),
                    ),
                    (Summary::default(), vec![], false, (vec![], vec![])),
                ]
            }
        };
        let [first, second] = expected;
        assert_eq!(found[0], first, "{change:?}: the first restart");
        assert_eq!(found[1], second, "{change:?}: the second restart");
        let stand = match change {
            Change::Nothing | Change::Renumbered => {
                let listing = |names: &[&str]| -> Vec<String> {
                    names.iter().map(|name| name.to_string()).collect()
                };
                [
                    listing(&["a.md"]),
                    listing(&[]),
                    listing(&["d"]),
                    listing(&["x.txt"]),
                ]
            }
            _ => left,
        };
        assert_eq!(
            stands(),
            stand,
            "{change:?}: where the entry is after the last restart"
        );
    }
    assert_eq!(
        move_kill_tests::spawned() - before,
        picked.len(),
        "the children of the rows this run takes"
    );
}

/// An unknown entry at a private name is kept and named: a regular file's
/// move killed once its record witnessed its placeholder, the placeholder
/// then replaced by another program's file, is pending with that name in
/// both restarts, the file and the open record kept. Nothing replaced, and
/// every device renumbered, the placeholder is proved by the number its
/// record witnesses, by the rule that outlives a restart: the first restart
/// removes it and restores the move, and the second finds nothing. Nothing
/// replaced, and the sync of the private name's folder failing once, the
/// first restart removes the placeholder and decides nothing more, the open
/// record kept, and the second restores the move.
#[cfg(unix)]
#[test]
fn an_unknown_entry_at_a_private_name_is_kept_and_named() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "an_unknown_entry_at_a_private_name_is_kept_and_named",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }

    let rows = ["replaced", "renumbered", "barrier fails"];
    let picked = move_kill_tests::rows(rows.len());
    assert_eq!(picked.len(), move_kill_tests::row_count(rows.len()));
    let before = move_kill_tests::spawned();
    for index in &picked {
        let row = rows[*index];
        let at = store_at(Point::Durable(Transition::Witnessed));
        let (tree, id, dispatch) = killed_move(&test, "file", &at);
        assert_eq!(
            dispatch,
            ["Stable"],
            "{row}: the class of the move, and no leg"
        );
        let _volume = move_hooks::volume(&tree.key);
        let names = names(&tree, MOVED);
        let private = tree.disk(&names.private);
        let placeholder = snapshot(&private);
        assert!(
            placeholder.is_some(),
            "{row}: the seal's placeholder is at the private name"
        );
        if row == "replaced" {
            // Another program's file, made while the placeholder stands so
            // that it cannot take the placeholder's inode, is renamed over
            // it.
            let beside = tree.disk(&format!("{}.foreign", names.private));
            std::fs::write(&beside, "another program's file\n").unwrap();
            std::fs::rename(&beside, &private).unwrap();
            let inode = |found: Option<(u64, u64, Option<Vec<u8>>)>| found.map(|(_, ino, _)| ino);
            assert_ne!(
                inode(snapshot(&private)),
                inode(placeholder),
                "{row}: the other program's file at the private name is another inode than the \
                 placeholder"
            );
        }
        let _renumbered = (row == "renumbered").then(|| move_hooks::renumber(&tree.key, 0x1000));
        let fails: Vec<Fail> = (row == "barrier fails")
            .then(|| Fail {
                scope: Scope::Tree,
                item: "notes".to_string(),
                point: Point::PrivateRemoveSync,
            })
            .into_iter()
            .collect();
        let (open, held_there, source) = (
            open_bytes(&tree, &id),
            snapshot(&private),
            snapshot(&tree.disk(FILE)),
        );

        let found =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &fails, |workspace, _| {
                let found = summary(&workspace.replay_moves().unwrap());
                (
                    found,
                    open_bytes(&tree, &id),
                    snapshot(&private),
                    records(&tree),
                )
            });

        let restored = || Summary {
            restored: vec![(id.clone(), FILE.to_string(), MOVED.to_string())],
            ..Summary::default()
        };
        match row {
            "replaced" => {
                let kept = || {
                    let pending = vec![(
                        id.clone(),
                        PendingCause::PrivateUnresolved,
                        Some(names.private.clone()),
                    )];
                    (
                        Summary {
                            pending,
                            ..Summary::default()
                        },
                        open.clone(),
                        held_there.clone(),
                        (vec![format!("{id}.json")], vec![]),
                    )
                };
                assert_eq!(
                    found[0],
                    kept(),
                    "the first restart keeps the other program's file and the open record, and \
                     names the private name"
                );
                assert_eq!(found[1], kept(), "the second restart does the same");
            }
            "renumbered" => {
                assert_eq!(
                    found[0],
                    (restored(), None, None, (vec![], vec![])),
                    "the first restart removes the placeholder it proves by its record and \
                     restores the move"
                );
                assert_eq!(
                    found[1],
                    (Summary::default(), None, None, (vec![], vec![])),
                    "the second restart finds nothing"
                );
            }
            _ => {
                let undecided = Summary {
                    pending: vec![(id.clone(), PendingCause::Unobserved, None)],
                    ..Summary::default()
                };
                assert_eq!(
                    found[0],
                    (
                        undecided,
                        open.clone(),
                        None,
                        (vec![format!("{id}.json")], vec![])
                    ),
                    "the sync of the private name's folder failing, the first restart removes the \
                     placeholder, decides nothing more and keeps the open record"
                );
                assert_eq!(
                    found[1],
                    (restored(), None, None, (vec![], vec![])),
                    "the second restart restores the move"
                );
            }
        }
        assert_eq!(
            (snapshot(&tree.disk(FILE)), snapshot(&tree.disk(MOVED))),
            (source, None),
            "{row}: the source keeps its bytes and its number, and nothing is at the destination"
        );
    }
    assert_eq!(
        move_kill_tests::spawned() - before,
        picked.len(),
        "the children of the rows this run takes"
    );
}

/// A resumed move is owned until its value goes: a folder's move whose
/// destination's folder could not be synced is uncertain, its value let
/// go. A replay whose end of its work on the move fails once hands back
/// no value, and keeps the move pending with its open record; the next
/// replay resumes it. While the value lives a third replay names the move
/// live and decides nothing of it; once it is dropped the next replay
/// resumes it again. A completed move is never resumed: a resumed value is
/// finished up to its installed switch, then, between a replay's first
/// read and its ownership, to its done record and dropped; that replay
/// reports the move completed, resumes nothing, and leaves the done
/// record's bytes as they were, the entry at its destination.
#[test]
fn a_resumed_move_is_owned_until_its_value_goes() {
    let tree = tree();
    with_folder(&tree);
    let library = Library::open_at(tree.config.clone()).unwrap();
    let workspace = &open(&library, tree.root.path());
    let _volume = move_hooks::volume(&tree.key);
    let plan = planned_from(workspace, FOLDER, FOLDER_MOVED);
    let evidence = plan
        .read_sources(workspace, MoveManifest::default())
        .unwrap();
    let sealed = plan.seal(workspace, evidence);
    let sealed = sealed.unwrap_or_else(|fault| panic!("the move is not sealed: {fault:?}"));
    let id = sealed.intent_id().to_string();
    let log = move_hooks::log(&[tree.key.as_path()]);
    let failing = move_hooks::fail_at(&tree.key, "archive", Point::NativeDestSync, 1);
    let published = workspace.publish_move(sealed);
    drop(failing);
    let legs: Vec<(MoveLeg, String)> = log
        .entries()
        .into_iter()
        .filter_map(|(point, item)| match point {
            Point::LegTaken(leg) => Some((leg, item)),
            _ => None,
        })
        .collect();
    drop(log);
    assert_eq!(
        legs,
        [(MoveLeg::Native, FOLDER.to_string())],
        "the move takes one leg"
    );
    assert!(
        matches!(published, Err(MoveFault::Uncertain { .. })),
        "a move whose destination's folder was not synced is uncertain: {published:?}"
    );
    drop(published);

    let resumed = || Summary {
        resumed: vec![(id.clone(), MoveLeg::Replayed)],
        ..Summary::default()
    };
    let stands = || ["notes", FOLDER, "archive", FOLDER_MOVED].map(|dir| listed(&tree.disk(dir)));
    let listing =
        |names: &[&str]| -> Vec<String> { names.iter().map(|name| name.to_string()).collect() };
    let at_destination = [
        listing(&["a.md"]),
        listing(&[]),
        listing(&["d"]),
        listing(&["x.txt"]),
    ];
    let failing = move_hooks::fail_at(&tree.key, FOLDER, Point::IntentReplayed, 1);
    let ended = workspace.replay_moves().unwrap();
    drop(failing);
    assert_eq!(
        (summary(&ended), records(&tree), stands()),
        (
            Summary {
                pending: vec![(id.clone(), PendingCause::Unobserved, None)],
                ..Summary::default()
            },
            (vec![format!("{id}.json")], vec![]),
            at_destination.clone()
        ),
        "the end of its replay failing, the landed move is pending with its open record and no \
         value is handed back"
    );
    drop(ended);
    let first = workspace.replay_moves().unwrap();
    assert_eq!(
        summary(&first),
        resumed(),
        "the next replay resumes the move"
    );
    let second = workspace.replay_moves().unwrap();
    assert_eq!(
        summary(&second),
        Summary {
            live: vec![id.clone()],
            ..Summary::default()
        },
        "while its value lives, a replay names the move live alone"
    );
    drop(first);
    let third = workspace.replay_moves().unwrap();
    assert_eq!(
        summary(&third),
        resumed(),
        "once its value is dropped, the move is resumed again"
    );

    let mut values = third.resumed.into_iter();
    let (Some(mut published), None) = (values.next(), values.next()) else {
        panic!("one move is resumed, as asserted above");
    };
    let root = published.install_root(workspace);
    let mut parts = published.verified_parts(workspace);
    let part = parts
        .next_part()
        .map(|part| part.map(|part| part.path().to_string()));
    let marked = published.mark_installed(workspace, &std::collections::HashMap::new());
    assert_eq!(
        (
            format!("{root:?}"),
            format!("{part:?}"),
            format!("{marked:?}")
        ),
        (
            "Done(())".to_string(),
            "None".to_string(),
            "Done([])".to_string()
        ),
        "the resumed value installs its root, has no part, and writes its installed switch"
    );

    // Between the next replay's first read and its ownership, the value
    // removes its sources, writes its done record, and is dropped.
    let value = Arc::new(Mutex::new(Some(published)));
    let answered = Arc::new(Mutex::new(None));
    let done = tree.store.join(format!("moves/{id}.json"));
    let finishing = {
        let (scope, value, answered) =
            (tree.key.clone(), Arc::clone(&value), Arc::clone(&answered));
        let (workspace, done) = (Arc::clone(workspace), done.clone());
        move_hooks::observe(move |reached| {
            if reached.scope != scope || reached.point != Point::ReplayScanned {
                return Ok(());
            }
            let taken = value.lock().unwrap().take();
            if let Some(mut published) = taken {
                let removed = published.remove_sources(&workspace, 32);
                let committed = published.commit(&workspace);
                drop(published);
                let ends = (
                    format!("{removed:?}"),
                    matches!(committed, Outcome::Done(_)),
                );
                *answered.lock().unwrap() = Some((ends, std::fs::read(&done).ok()));
            }
            Ok(())
        })
    };
    let fourth = workspace.replay_moves().unwrap();
    drop(finishing);
    let answered = answered.lock().unwrap().take();
    let Some((ends, written)) = answered else {
        panic!("the value was not finished between the replay's two reads");
    };
    assert_eq!(
        ends,
        ("Done(0)".to_string(), true),
        "the value removes its sources and writes its done record"
    );
    assert_eq!(
        summary(&fourth),
        Summary {
            completed: vec![id.clone()],
            ..Summary::default()
        },
        "the replay reports the move completed and resumes nothing"
    );
    let state = written.as_deref().map(|bytes| {
        let record: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        record["state"].as_str().map(str::to_string)
    });
    assert_eq!(
        (state, std::fs::read(&done).ok()),
        (Some(Some("Done".to_string())), written),
        "the done record is as the value wrote it"
    );
    assert_eq!(
        stands(),
        at_destination,
        "the entry is at its destination after the last replay"
    );
}

/// A case is decided only once its visible name is durable, and only from
/// names observed: a folder's move killed before its rename has its entry
/// at its source, and the first restart, the sync of the source's folder
/// failing once, decides nothing and keeps the open record; the second
/// restores the move. Killed once its rename returned and before any
/// folder was synced, its entry is at its destination, and the first
/// restart, the sync of the destination's folder failing once, or that of
/// the source's folder, or the look at the source, resumes nothing, holds
/// nothing and keeps the open record; the second resumes the move. After
/// the last restart the entry is at its source where the move is restored
/// and at its destination where it is resumed.
#[test]
fn a_case_is_decided_only_after_its_visible_name_is_durable() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "a_case_is_decided_only_after_its_visible_name_is_durable",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }

    // Each row: where the move is killed, and the step of the first
    // restart that fails once, at its item.
    let rows = [
        (Point::NativeRename, Point::VisibleSync, "notes"),
        (Point::NativeSourceSync, Point::VisibleSync, "archive"),
        (Point::NativeSourceSync, Point::VisibleSync, "notes"),
        (Point::NativeSourceSync, Point::ReplaySourceLook, FOLDER),
    ];
    let picked = move_kill_tests::rows(rows.len());
    assert_eq!(picked.len(), move_kill_tests::row_count(rows.len()));
    let before = move_kill_tests::spawned();
    for index in &picked {
        let (cut, point, item) = rows[*index];
        let row = format!("{cut:?}, {point:?} failing at {item}");
        let (tree, id, dispatch) = killed_move(&test, "folder", &tree_at(cut));
        assert_eq!(
            dispatch,
            ["Stable", "Native"],
            "{row}: the class of the move, and its leg"
        );
        let _volume = move_hooks::volume(&tree.key);
        let fails = [Fail {
            scope: Scope::Tree,
            item: item.to_string(),
            point,
        }];
        let found =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &fails, |workspace, _| {
                let found = summary(&workspace.replay_moves().unwrap());
                (found, records(&tree))
            });
        let kept = || (vec![format!("{id}.json")], vec![]);
        let undecided = Summary {
            pending: vec![(id.clone(), PendingCause::Unobserved, None)],
            ..Summary::default()
        };
        assert_eq!(
            found[0],
            (undecided, kept()),
            "{row}: the first restart decides nothing"
        );
        let listing =
            |names: &[&str]| -> Vec<String> { names.iter().map(|name| name.to_string()).collect() };
        let (decided, stand) = if cut == Point::NativeRename {
            let restored = (id.clone(), FOLDER.to_string(), FOLDER_MOVED.to_string());
            let restored = Summary {
                restored: vec![restored],
                ..Summary::default()
            };
            let at_source = [
                listing(&["a.md", "d"]),
                listing(&["x.txt"]),
                listing(&[]),
                listing(&[]),
            ];
            ((restored, (vec![], vec![])), at_source)
        } else {
            let resumed = Summary {
                resumed: vec![(id.clone(), MoveLeg::Replayed)],
                ..Summary::default()
            };
            let at_destination = [
                listing(&["a.md"]),
                listing(&[]),
                listing(&["d"]),
                listing(&["x.txt"]),
            ];
            ((resumed, kept()), at_destination)
        };
        assert_eq!(found[1], decided, "{row}: the second restart decides");
        let stands = ["notes", FOLDER, "archive", FOLDER_MOVED].map(|dir| listed(&tree.disk(dir)));
        assert_eq!(
            stands, stand,
            "{row}: where the entry is after the last restart"
        );
    }
    assert_eq!(
        move_kill_tests::spawned() - before,
        picked.len(),
        "the children of the rows this run takes"
    );
}

#[cfg(unix)]
#[test]
fn a_duplicate_left_by_a_killed_restore_is_removed_and_not_restored_again() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "a_duplicate_left_by_a_killed_restore_is_removed_and_not_restored_again",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }
    for beside in [false, true] {
        let (tree, id, _) = killed_move(&test, "link", &tree_at(Point::LinkDest));
        let _volume = move_hooks::volume(&tree.key);
        let p = tree.disk(&names(&tree, MOVED).private);
        let file = snapshot(&p).unwrap();
        let cut = if beside {
            std::fs::write(tree.disk(FILE), "foreign").unwrap();
            Point::BesidePublishSync
        } else {
            Point::RestoreSourceSync
        };
        move_kill_tests::kill(
            &test,
            "replay",
            &tree_at(cut),
            &tree.config,
            tree.root.path(),
        );
        let visible = tree.disk(if beside { "notes/a copy.md" } else { FILE });
        assert_eq!(snapshot(&p).as_ref(), Some(&file));
        let reports =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &[], |workspace, _| {
                let log = move_hooks::log(&[workspace.root()]);
                let replay = workspace.replay_moves().unwrap();
                assert!(!log
                    .entries()
                    .iter()
                    .any(|(p, _)| matches!(p, Point::RestoreSource | Point::BesidePublish)));
                assert_eq!(snapshot(&visible).as_ref(), Some(&file));
                assert!(!p.exists());
                if beside {
                    assert_eq!(std::fs::read(tree.disk(FILE)).unwrap(), b"foreign");
                }
                (
                    summary(&replay),
                    replay
                        .held
                        .first()
                        .and_then(|h| h.beside().map(str::to_owned)),
                )
            });
        let first = if beside {
            (held_empty(&id), Some("a copy.md".to_owned()))
        } else {
            (restored(&id, FILE, MOVED), None)
        };
        assert_eq!(reports, [first, (Summary::default(), None)]);
    }
}

/// Leave the sealed file at the private name as after a detach. With no
/// occupant yet, race the restore by taking the source at the link call.
#[cfg(unix)]
#[track_caller]
fn replay_file_beside(tree: &Tree, src: &str, dst: &str, occupied: Option<&str>, copy: &str) {
    let library = Library::open_at(tree.config.clone()).unwrap();
    let workspace = open(&library, tree.root.path());
    let _volume = move_hooks::volume(&tree.key);
    let plan = planned_from(&workspace, src, dst);
    let evidence = plan
        .read_sources(&workspace, MoveManifest::default())
        .unwrap();
    drop(plan.seal(&workspace, evidence).unwrap());
    let names = names(tree, dst);
    let file = snapshot(&tree.disk(src)).unwrap();
    let private = tree.disk(&names.private);
    std::fs::rename(tree.disk(src), &private).unwrap();
    let _race = if let Some(path) = occupied {
        std::fs::write(tree.disk(path), "foreign").unwrap();
        None
    } else {
        let key = tree.key.clone();
        let path = tree.disk(src);
        Some(move_hooks::observe(move |step| {
            if step.scope == key && step.point == Point::RestoreSource {
                std::fs::write(&path, "foreign")?;
            }
            Ok(())
        }))
    };
    let log = move_hooks::log(&[&tree.key]);
    let replay = workspace.replay_moves().unwrap();
    let steps = log.entries();
    if occupied != Some(src) {
        assert!(steps.contains(&(Point::RestoreSource, src.to_owned())));
    }
    assert_eq!(summary(&replay), held_empty(&names.id));
    assert_eq!(replay.held[0].beside(), Some(copy));
    let beside = format!("notes/{copy}");
    assert!(steps
        .iter()
        .take_while(|(point, _)| *point != Point::BesidePublish)
        .any(|(point, path)| *point == Point::NumberRead && path == &beside));
    assert_eq!(snapshot(&tree.disk(&beside)), Some(file));
    assert_eq!(
        std::fs::read(tree.disk(occupied.unwrap_or(src))).unwrap(),
        b"foreign"
    );
    assert!(!private.exists());
    assert!(open_bytes(tree, &names.id).is_none());
}

#[cfg(unix)]
#[test]
fn a_file_collision_at_restore_keeps_the_detached_entry_beside_the_source() {
    replay_file_beside(&tree(), FILE, MOVED, None, "a copy.md");
    let test = "a_file_collision_at_restore_keeps_the_detached_entry_beside_the_source";
    if let Some(base) = crate::workspace::casefold_test_dir(test) {
        let tree = tree_in(tempfile::TempDir::new_in(base).unwrap());
        replay_file_beside(&tree, FILE, CASED, Some(CASED), "a copy.md");
    }
}

#[cfg(unix)]
#[test]
fn a_nested_restore_fits_the_copy_name_to_the_folder_limit() {
    let tree = tree();
    let src = format!("notes/{}.md", "a".repeat(252));
    std::fs::rename(tree.disk(FILE), tree.disk(&src)).unwrap();
    let copy = format!("{} copy.md", "a".repeat(247));
    replay_file_beside(&tree, &src, MOVED, Some(&src), &copy);
}

#[cfg(unix)]
#[test]
fn a_beside_name_is_recorded_and_proved_before_it_is_published() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "a_beside_name_is_recorded_and_proved_before_it_is_published",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }
    for row in ["free", "fault", "replaced", "full"] {
        let (tree, id, _) = killed_move(&test, "link", &tree_at(Point::LinkDest));
        let _volume = move_hooks::volume(&tree.key);
        let p = tree.disk(&names(&tree, MOVED).private);
        let file = snapshot(&p).unwrap();
        std::fs::write(tree.disk(FILE), "foreign").unwrap();
        let copy = tree.disk("notes/a copy.md");
        if row == "full" {
            for n in 1..=16 {
                std::fs::write(
                    tree.disk("notes")
                        .join(crate::rooted_fs::beside_leaf("a.md".as_ref(), n)),
                    "taken",
                )
                .unwrap();
            }
        }
        let fails: Vec<_> = matches!(row, "fault" | "replaced")
            .then(|| Fail {
                scope: Scope::Store,
                item: format!("moves/{id}.json"),
                point: Point::Store(Stage::SwapDirSync),
            })
            .into_iter()
            .collect();
        let found =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &fails, |workspace, nth| {
                let log = move_hooks::log(&[workspace.root(), &tree.store]);
                let replay = workspace.replay_moves().unwrap();
                let recorded = Point::Durable(Transition::BesideRecorded);
                let published = Point::BesidePublish;
                let steps: Vec<_> = log
                    .entries()
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| *p == recorded || *p == published)
                    .collect();
                assert_eq!(std::fs::read(tree.disk(FILE)).unwrap(), b"foreign");
                if row == "full" {
                    assert!(steps.is_empty());
                    assert_eq!(snapshot(&p).as_ref(), Some(&file));
                    return Summary {
                        pending: vec![(
                            id.clone(),
                            PendingCause::PrivateUnresolved,
                            Some(names(&tree, MOVED).private),
                        )],
                        ..Summary::default()
                    } == summary(&replay);
                }
                if nth == 0 && !fails.is_empty() {
                    assert!(steps.is_empty());
                    assert!(!copy.exists());
                    assert_eq!(snapshot(&p).as_ref(), Some(&file));
                    let open: serde_json::Value =
                        serde_json::from_slice(&open_bytes(&tree, &id).unwrap()).unwrap();
                    assert_eq!(open["beside"], "a copy.md");
                    if row == "replaced" {
                        std::fs::write(&copy, "taken").unwrap();
                    }
                    assert_eq!(summary(&replay), undecided(&id, PendingCause::Unproved));
                } else if nth == 1 && fails.is_empty() {
                    assert!(steps.is_empty());
                    assert_eq!(summary(&replay), Summary::default());
                } else {
                    let expected = if row == "fault" {
                        vec![published]
                    } else {
                        vec![recorded, published]
                    };
                    assert_eq!(steps, expected);
                    assert_eq!(summary(&replay), held_empty(&id));
                    let leaf = if row == "replaced" {
                        assert_eq!(std::fs::read(&copy).unwrap(), b"taken");
                        "a copy 2.md"
                    } else {
                        "a copy.md"
                    };
                    assert_eq!(replay.held[0].beside(), Some(leaf));
                    assert_eq!(
                        snapshot(&tree.disk("notes").join(leaf)).as_ref(),
                        Some(&file)
                    );
                    assert!(!p.exists());
                }
                true
            });
        assert_eq!(found, [true, true], "{row}");
    }
}

fn restored(id: &str, src: &str, dst: &str) -> Summary {
    Summary {
        restored: vec![(id.to_owned(), src.to_owned(), dst.to_owned())],
        ..Summary::default()
    }
}

fn undecided(id: &str, cause: PendingCause) -> Summary {
    Summary {
        pending: vec![(id.to_owned(), cause, None)],
        ..Summary::default()
    }
}

fn held_empty(id: &str) -> Summary {
    Summary {
        held: vec![(id.to_owned(), vec![], vec![])],
        ..Summary::default()
    }
}

#[cfg(unix)]
#[test]
fn a_private_link_goes_only_after_its_visible_name_is_synced() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "a_private_link_goes_only_after_its_visible_name_is_synced",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }
    for cut in [
        Point::ProbeLinkSync,
        Point::LinkDestSync,
        Point::ProbeRemoveSync,
    ] {
        let (tree, id, dispatch) = killed_move(&test, "link", &tree_at(cut));
        assert_eq!(dispatch, ["Stable", "Link"]);
        let _volume = move_hooks::volume(&tree.key);
        let names = names(&tree, MOVED);
        let landed = cut == Point::LinkDestSync;
        let (visible, hidden) = if landed {
            ("archive", &names.private)
        } else {
            ("notes", &names.probe)
        };
        let absent = cut == Point::ProbeRemoveSync;
        let faults: Vec<_> = absent
            .then(|| Fail {
                scope: Scope::Tree,
                point: Point::PrivateRemoveSync,
                item: "archive".into(),
            })
            .into_iter()
            .collect();
        let reports =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &faults, |workspace, nth| {
                let log = move_hooks::log(&[workspace.root(), &tree.store]);
                let replay = workspace.replay_moves().unwrap();
                let steps = log.entries();
                let position = |p, name: &str| {
                    steps
                        .iter()
                        .position(|(point, item)| *point == p && item == name)
                        .unwrap_or_else(|| panic!("missing {p:?} at {name} in {steps:?}"))
                };
                if nth == 0 && !absent {
                    assert!(
                        position(Point::VisibleSync, visible)
                            < position(Point::PrivateRemove, hidden)
                    );
                }
                if absent && nth == 1 {
                    assert!(
                        position(Point::PrivateRemoveSync, "archive")
                            < position(
                                Point::Store(Stage::DropReread),
                                &format!("moves/{id}.json")
                            )
                    );
                }
                (summary(&replay), open_bytes(&tree, &id).is_some())
            });
        if landed {
            for report in reports {
                assert_eq!(
                    report,
                    (
                        Summary {
                            resumed: vec![(id.clone(), MoveLeg::Replayed)],
                            ..Summary::default()
                        },
                        true
                    )
                );
            }
        } else if absent {
            assert_eq!(
                reports,
                [
                    (undecided(&id, PendingCause::Unobserved), true),
                    (restored(&id, FILE, MOVED), false)
                ]
            );
        } else {
            assert_eq!(
                reports,
                [
                    (restored(&id, FILE, MOVED), false),
                    (Summary::default(), false)
                ]
            );
        }
        assert!(!tree.disk(&names.private).exists() && !tree.disk(&names.probe).exists());
        assert_eq!(
            std::fs::read_to_string(tree.disk(if landed { MOVED } else { FILE })).unwrap(),
            TEXT
        );
    }
}

#[test]
fn an_entry_moved_by_rename_goes_back_by_one_rename() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "an_entry_moved_by_rename_goes_back_by_one_rename",
    );
    if let Some(child) = move_kill_tests::child() {
        child_runs(&child);
    }
    for row in ["free", "taken", "raced", "cut"] {
        let (tree, id, dispatch) =
            killed_move(&test, "case-folder", &tree_at(Point::CaseFirstSync));
        assert_eq!(dispatch, ["Stable", "CaseOnly"]);
        let _volume = move_hooks::volume(&tree.key);
        let _case = move_hooks::feed_case_only(&tree.key, FOLDER);
        let src = tree.disk(FOLDER);
        let number = |p: &Path| FileNumber::at_path(p).unwrap().unwrap().0;
        let record: serde_json::Value =
            serde_json::from_slice(&open_bytes(&tree, &id).unwrap()).unwrap();
        let private = tree.disk(&format!(
            "notes/{}",
            record["private_leaf"].as_str().unwrap()
        ));
        let original = number(&private);
        let foreign = Arc::new(Mutex::new(None));
        if row == "taken" {
            std::fs::create_dir(&src).unwrap();
            *foreign.lock().unwrap() = Some(number(&src));
        }
        let mut faults = Vec::new();
        if row == "cut" {
            move_kill_tests::kill(
                &test,
                "replay",
                &tree_at(Point::RestoreSourceSync),
                &tree.config,
                tree.root.path(),
            );
            faults.push(Fail {
                scope: Scope::Tree,
                item: "notes".into(),
                point: Point::PrivateRemoveSync,
            });
        }
        let reports =
            move_kill_tests::restarts(&tree.config, tree.root.path(), &faults, |workspace, nth| {
                let (key, plant, observed) = (tree.key.clone(), src.clone(), Arc::clone(&foreign));
                let _race = move_hooks::observe(move |step| {
                    if row == "raced" && step.scope == key && step.point == Point::RestoreSource {
                        std::fs::create_dir(&plant)?;
                        *observed.lock().unwrap() = Some(FileNumber::at_path(&plant)?.unwrap().0);
                    }
                    Ok(())
                });
                let log = move_hooks::log(&[workspace.root()]);
                let replay = workspace.replay_moves().unwrap();
                if nth == 0 && row == "free" {
                    let calls: Vec<_> = log
                        .entries()
                        .into_iter()
                        .filter(|(p, _)| {
                            matches!(p, Point::RestoreSource | Point::LinkDest | Point::ProbeLink)
                        })
                        .collect();
                    assert_eq!(calls, [(Point::RestoreSource, FOLDER.to_string())]);
                }
                (
                    summary(&replay),
                    replay
                        .held
                        .first()
                        .and_then(|held| held.beside().map(str::to_owned)),
                    open_bytes(&tree, &id).is_some(),
                )
            });
        assert!(!private.exists(), "{row}");
        let restored = (restored(&id, FOLDER, "notes/D"), None, false);
        let empty = (Summary::default(), None, false);
        match row {
            "free" => {
                assert_eq!(reports, [restored, empty]);
                assert_eq!(number(&src), original);
            }
            "cut" => {
                assert_eq!(
                    reports,
                    [
                        (undecided(&id, PendingCause::Unobserved), None, true),
                        restored
                    ]
                );
                assert_eq!(number(&src), original);
            }
            _ => {
                assert_eq!(
                    reports,
                    [(held_empty(&id), Some("d copy".into()), false), empty]
                );
                assert_eq!(number(&tree.disk("notes/d copy")), original);
                assert_eq!(Some(number(&src)), *foreign.lock().unwrap());
                assert!(listed(&src).is_empty());
            }
        }
    }
}
