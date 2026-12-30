//! The replay of a workspace's moves: what a pass reads, owns and proves
//! before it decides, and how it settles a reservation, a move whose seal
//! was cut short before its placeholder was witnessed. Every test here
//! runs on a volume a move test picks ([`move_hooks::volume`]) and is Unix
//! only: a reservation is a record of the Unix shape, and the records the
//! other tests settle are written on the same volumes. Only some of the
//! tests make a placeholder.

#[cfg(unix)]
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{mpsc, Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use crate::library::Library;
#[cfg(unix)]
use crate::move_hooks::{self, Observing, Point, Transition};
#[cfg(unix)]
use crate::move_intent::tests::{OPEN_EXT4, OPEN_EXT4_ID};
#[cfg(unix)]
use crate::move_kill_tests::{self, Child, Fail, KillAt, Scope};
#[cfg(unix)]
use crate::sidecar_store::stages::Stage;
#[cfg(unix)]
use crate::sidecar_store::Outcome;
#[cfg(unix)]
use crate::{
    HeldMove, HeldPath, HeldPhase, MoveArm, MoveClass, MoveFault, MoveManifest, MovePlan,
    MoveReplay, MoveSource, MovedLineage, PendingCause, PrivateRole, RawDomain, SealedMove,
    SourceKind, SourceState, Workspace,
};

/// The fixture's one file, what it holds, and the names the tests move it
/// to: into another folder, and to another case of its own name.
#[cfg(unix)]
const FILE: &str = "notes/a.md";
#[cfg(unix)]
const TEXT: &str = "alpha\n";
#[cfg(unix)]
const MOVED: &str = "archive/a.md";
#[cfg(unix)]
const CASED: &str = "notes/A.md";

#[cfg(unix)]
const EPOCH: &str = "00112233445566778899aabbccddeeff";

/// How long a test waits for another thread to reach a step.
#[cfg(unix)]
const BOUND: Duration = Duration::from_secs(60);

/// A registered workspace over a directory of its own, closed, that holds
/// the file `notes/a.md` and an empty folder `archive`.
#[cfg(unix)]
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

#[cfg(unix)]
fn tree() -> Tree {
    let (home, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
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

#[cfg(unix)]
impl Tree {
    /// Where the root-relative `rel` is on disk.
    fn disk(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }
}

#[cfg(unix)]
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
#[cfg(unix)]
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
#[cfg(unix)]
#[track_caller]
fn planned(workspace: &Workspace, to: &str) -> MovePlan {
    planned_from(workspace, FILE, to)
}

/// Plan the move of `from` to `to`, which must be planned once, with the
/// stable class, as a recorded move.
#[cfg(unix)]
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
#[cfg(unix)]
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
#[cfg(unix)]
type Held = (
    String,
    Vec<(String, String, HeldPhase)>,
    Vec<(String, PrivateRole)>,
);

/// What a replay answered, as these tests compare it, every list whole.
#[cfg(unix)]
#[derive(Debug, Default, PartialEq, Eq)]
struct Summary {
    unreadable: Vec<String>,
    live: Vec<String>,
    restored: Vec<(String, String, String)>,
    completed: Vec<String>,
    held: Vec<Held>,
    pending: Vec<(String, PendingCause, Option<String>)>,
}

#[cfg(unix)]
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

#[cfg(unix)]
fn summary(replay: &MoveReplay) -> Summary {
    let restored = replay.restored.iter().map(|restored| {
        let (id, src, dst) = (restored.intent_id(), restored.src(), restored.dst());
        (id.to_string(), src.to_string(), dst.to_string())
    });
    let pending = replay.pending.iter().map(|pending| {
        let private = pending.private_name().map(str::to_string);
        (pending.intent_id().to_string(), pending.cause(), private)
    });
    Summary {
        unreadable: replay.unreadable.clone(),
        live: replay.live.clone(),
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
#[cfg(unix)]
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
#[cfg(unix)]
fn records(tree: &Tree) -> (Vec<String>, Vec<String>) {
    let (moves, held) = (tree.store.join("moves"), tree.store.join("moves-held"));
    (listed(&moves), listed(&held))
}

/// The volume of the tree's root, as a move test that picked it reads it.
#[cfg(unix)]
fn root_domain(tree: &Tree) -> RawDomain {
    let root = cap_std::fs::Dir::open_ambient_dir(&tree.key, cap_std::ambient_authority());
    let read = crate::move_volume::read_domain(&root.unwrap()).unwrap();
    move_hooks::relabelled(&tree.key, read)
}

/// `domain` as the read of another volume of the same filesystem: its
/// filesystem id, or its UUID, is another.
#[cfg(unix)]
fn elsewhere(domain: RawDomain) -> RawDomain {
    let mut other = domain;
    match &mut other {
        RawDomain::Linux { fsid, .. } => fsid[0] ^= 1,
        RawDomain::Mac { volume_uuid, .. } => volume_uuid.get_or_insert([0; 16])[0] ^= 1,
        RawDomain::Windows { .. } | RawDomain::Other => {
            panic!("the root of a Unix test reads a volume of no Unix shape")
        }
    }
    other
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
#[cfg(unix)]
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
/// under `root` was planned with.
#[cfg(unix)]
fn dispatching(root: &Path) -> Observing {
    let root = root.to_path_buf();
    move_hooks::observe(move |reached| {
        if reached.scope == root {
            if let Point::Classified(arm) = reached.point {
                let mut out = io::stdout().lock();
                let _ = write!(out, "\ndispatch {arm:?}\n").and_then(|()| out.flush());
            }
        }
        Ok(())
    })
}

/// What the child of a kill in these tests does: it opens the workspace it
/// was given, picks the volume of a move test, says each class its moves
/// are planned with, arms its kill point and runs its scenario: `seal`
/// seals the move of the fixture's file to `archive/a.md`, `spare` the
/// change of its name's case to `notes/A.md`, and `replay` replays the
/// workspace's moves. Every child was to be killed inside its scenario.
#[cfg(unix)]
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
        other => panic!("no scenario {other}"),
    };
    panic!(
        "the {} child ran past its kill point: {ran}",
        child.scenario()
    );
}

/// A point of a seal of the workspace root's tree.
#[cfg(unix)]
fn tree_at(point: Point) -> KillAt {
    KillAt {
        scope: Scope::Tree,
        point,
        nth: 1,
    }
}

/// A point of the store's.
#[cfg(unix)]
fn store_at(point: Point) -> KillAt {
    KillAt {
        scope: Scope::Store,
        point,
        nth: 1,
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
/// that one: a witnessed open record is no reservation, so the move is
/// pending, nothing is written, and the record is the one the seal last
/// wrote. A record whose name holds bytes that are no record when the pass
/// reads it again leaves the move pending, unproved, named by the paths
/// the first read found, with the file as it is and nothing written.
#[cfg(unix)]
#[test]
fn a_pass_decides_only_from_what_it_read_while_it_owned_the_intent() {
    let f = fixture();
    let plan = planned(&f.workspace, MOVED);
    let evidence = plan.read_sources(&f.workspace, carrying(MOVED)).unwrap();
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
        let id = names(&f.tree, MOVED).id;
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

        assert_eq!(
            summary(&replay),
            Summary {
                pending: vec![(id.clone(), PendingCause::Unobserved, None)],
                ..Summary::default()
            },
            "the pass decides from the witnessed record it read while it owned the move"
        );
        assert_ne!(witnessed, reservation, "the seal witnessed its placeholder");
        assert_eq!(
            (open_bytes(&f.tree, &id), envelope(&f.tree, &id)),
            (witnessed, None),
            "the record is the one the seal last wrote, and no envelope is written"
        );
    });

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
/// hold: a pass leaves the move pending, unobserved, looks at no private
/// name and at no source, and writes and removes nothing.
#[cfg(unix)]
#[test]
fn an_open_record_that_witnessed_its_spare_or_moves_a_folder_is_no_reservation() {
    for folder in [false, true] {
        let f = fixture();
        let sealed = if folder {
            seal_folder(&f.workspace)
        } else {
            let _fed = move_hooks::feed_case_only(&f.tree.key, FILE);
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
        let (stored, tree) = (records(&f.tree), user_tree(&f.tree));

        let log = move_hooks::log(&[f.tree.key.as_path()]);
        let replay = f.workspace.replay_moves().unwrap();
        let entries = log.entries().into_iter();
        let looks: Vec<(Point, String)> = entries
            .filter(|(point, _)| matches!(point, Point::PrivateLook | Point::ReplaySourceLook))
            .collect();
        drop(log);
        assert_eq!(
            (summary(&replay), looks),
            (
                Summary {
                    pending: vec![(id.clone(), PendingCause::Unobserved, None)],
                    ..Summary::default()
                },
                vec![]
            ),
            "a folder {folder}: the move is pending, and nothing is looked at"
        );
        assert_eq!(
            (open_bytes(&f.tree, &id), records(&f.tree)),
            (open, stored),
            "a folder {folder}: the open record stays and no envelope is written"
        );
        assert_eq!(
            user_tree(&f.tree),
            tree,
            "a folder {folder}: nothing in the tree changed"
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
