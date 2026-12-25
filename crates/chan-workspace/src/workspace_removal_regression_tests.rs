//! The removal facade against the states a delete can meet and must survive:
//! a trash operation during a delete's birth, a move interrupted on the
//! no-replace fallback, a remainder whose sibling name would be too long, an
//! interrupted write of an entry's own files, the stores' prefix matching,
//! and, across devices, an original or a copy another program changed
//! between two calls, a replay after a copy again, and a restore onto
//! another filesystem. The tests use the public calls and the crate's test
//! seams.

use super::*;
use crate::library::Library;
use crate::trash::{self, DeleteIntent, IntentMode};
use removal_hooks::Step;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};
use tempfile::TempDir;

/// A workspace with its startup recovery stopped, its removals crossing
/// devices when forced, so nothing but the test touches its tree or its
/// trash.
struct Fixture {
    workspace: Arc<Workspace>,
    library: Library,
    root: TempDir,
    _config: TempDir,
    forced: Option<removal_hooks::Guard>,
}

impl Fixture {
    /// A workspace whose removals cross devices only where they do.
    fn plain() -> Self {
        Self::made(false)
    }

    /// A workspace whose every removal crosses devices.
    fn forced() -> Self {
        Self::made(true)
    }

    fn made(forced: bool) -> Self {
        let config = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        Self::opened(library, root, config, forced)
    }

    fn opened(library: Library, root: TempDir, config: TempDir, forced: bool) -> Self {
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        let forced = forced.then(|| removal_hooks::force_cross_device(&workspace));
        Self {
            workspace,
            library,
            root,
            _config: config,
            forced,
        }
    }

    /// The same workspace closed and opened again, which runs the replay.
    fn reopen(self) -> Self {
        let Self {
            workspace,
            library,
            root,
            _config,
            forced,
        } = self;
        drop(workspace);
        let was_forced = forced.is_some();
        drop(forced);
        Self::opened(library, root, _config, was_forced)
    }

    fn ws(&self) -> &Workspace {
        &self.workspace
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.workspace.root().join(rel)
    }

    fn trash(&self) -> PathBuf {
        self.workspace.paths().trash.clone()
    }

    fn staging(&self) -> PathBuf {
        trash::staging_root(&self.workspace.paths().root)
    }

    /// Write `bytes` at `rel`, the file backdated an hour, so a check
    /// judges it by its marks at once.
    fn write(&self, rel: &str, bytes: &str) {
        let path = self.abs(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        backdate(&path);
    }

    /// The entry `id` as the trash lists it.
    fn listed(&self, id: &str) -> crate::trash::TrashEntry {
        self.ws()
            .trash_list()
            .unwrap()
            .into_iter()
            .find(|entry| entry.id == id)
            .unwrap_or_else(|| panic!("entry {id} is not listed"))
    }

    /// A folder at `rel` holding two files in two folders: four entries, the
    /// folder included. Answers what is below it.
    fn seed_folder(&self, rel: &str) -> BTreeMap<String, Vec<u8>> {
        self.write(&format!("{rel}/a.md"), "alpha");
        self.write(&format!("{rel}/sub/b.md"), "bravo!");
        files_below(&self.abs(rel))
    }

    fn reserve_and_plan(&self, rel: &str) -> (RemovalReservation, RemovalPlan) {
        let mut reservation = self.ws().reserve_removal(rel).unwrap();
        let plan = self.ws().plan_removal(&mut reservation, &|| false).unwrap();
        (reservation, plan)
    }

    fn stage(&self, rel: &str) -> (RemovalPlan, StagedRemoval) {
        let (reservation, plan) = self.reserve_and_plan(rel);
        let staged = self
            .ws()
            .stage_removal(&plan, reservation, &|| false)
            .unwrap();
        (plan, staged)
    }

    /// Stage and publish the removal of `rel`, answering its trash id too.
    fn publish(&self, rel: &str) -> (RemovalIssued, String) {
        let (plan, staged) = self.stage(rel);
        let id = staged.trash_id().to_string();
        (self.ws().remove_staged(&plan, staged).unwrap(), id)
    }

    /// `remove_verified` in batches of `batch` until none remain.
    fn remove_all(&self, issued: &mut RemovalIssued, batch: usize) {
        for _ in 0..1000 {
            if self.ws().remove_verified(issued, batch).unwrap().remaining == 0 {
                return;
            }
        }
        panic!("the batches do not end");
    }

    /// The hidden name of the removal `id` of a source in `dir`.
    fn tombstone(&self, dir: &str, id: &str) -> PathBuf {
        self.abs(dir)
            .join(format!("{}{id}", trash::TOMBSTONE_PREFIX))
    }

    /// A workspace whose graph and index hold `notes/a.md`,
    /// `notes/sub/b.md`, `kept.md` and the files `others` names.
    fn indexed(others: &[&str]) -> Self {
        let f = Self::plain();
        f.write("notes/a.md", "# A\nalpha [[kept]]\n");
        f.write("notes/sub/b.md", "# B\nbravo\n");
        f.write("kept.md", "# Kept\n[[notes/a]]\n");
        for other in others {
            f.write(other, "# Other\nkept too\n");
        }
        f.ws().reindex(None).unwrap();
        f
    }

    /// Remove `rel` on one device, complete.
    fn remove_now(&self, rel: &str) {
        let (reservation, plan) = self.reserve_and_plan(rel);
        self.ws().remove_planned(&plan, reservation).unwrap();
    }
}

/// Every file under `dir` with its bytes, and every other entry with `/`,
/// keyed by its path below `dir`; nothing when `dir` is absent.
fn files_below(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return out;
    }
    for entry in walkdir::WalkDir::new(dir).min_depth(1) {
        let entry = entry.unwrap();
        let rel = crate::fs_ops::rel_path_text(entry.path().strip_prefix(dir).unwrap());
        let bytes = if entry.file_type().is_file() {
            std::fs::read(entry.path()).unwrap()
        } else {
            b"/".to_vec()
        };
        out.insert(rel, bytes);
    }
    out
}

/// Set the modification time of the file at `path` an hour back: a check
/// judges a file by its marks only once they are older than its stamp
/// window.
fn backdate(path: &Path) {
    set_modified(path, SystemTime::now() - Duration::from_secs(3_600));
}

/// Set the modification time of the file at `path` to `time`.
fn set_modified(path: &Path, time: SystemTime) {
    std::fs::OpenOptions::new()
        .read(true)
        .write(cfg!(not(unix)))
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

/// The names under the trash's hidden prefix in `dir`.
fn hidden_names(dir: &Path) -> Vec<String> {
    names_in(dir)
        .into_iter()
        .filter(|name| name.starts_with(trash::TOMBSTONE_PREFIX))
        .collect()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The permission bits of the entry at `path`.
#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The target of the symlink at `path`, as the string it is.
#[cfg(unix)]
fn link_target(path: &Path) -> Option<std::ffi::OsString> {
    std::fs::read_link(path).ok().map(PathBuf::into_os_string)
}

/// The names in `dir`, read with `std::fs::read_dir`, which hides nothing.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The entry directories of `trash`, whatever they hold.
fn entry_dirs(trash: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(trash) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("{error}"),
    }
}

/// The entries of `trash` that hold a delete intent.
fn intents(trash: &Path) -> Vec<PathBuf> {
    entry_dirs(trash)
        .into_iter()
        .filter(|entry| entry.join(trash::INTENT_FILE).exists())
        .collect()
}

/// `paths` in byte order.
fn sorted(mut paths: Vec<String>) -> Vec<String> {
    paths.sort();
    paths
}

/// Plant an entry that expired long ago, at `id`.
fn plant_expired(trash: &Path, id: &str) -> PathBuf {
    let entry = trash.join(id);
    std::fs::create_dir_all(&entry).unwrap();
    std::fs::write(entry.join("payload"), "old").unwrap();
    std::fs::write(
        entry.join("meta.json"),
        r#"{"original_path":"old.md","deleted_at":0,"is_dir":false,"size":3}"#,
    )
    .unwrap();
    entry
}

/// A purge by id and a restore that reach an entry while it is being born,
/// its folder made and its intent not yet written, wait for the lock of
/// entry births, and then find the delete in flight that the birth became
/// (here already past its `meta.json`): the entry is left whole and the
/// answer is that the trash has no such entry.
#[test]
fn a_purge_or_restore_by_id_during_a_birth_leaves_the_delete_it_finds() {
    for restore in [false, true] {
        let f = Fixture::plain();
        let trash_dir = f.trash();
        std::fs::create_dir_all(&trash_dir).unwrap();
        let (events, event) = mpsc::channel();
        std::thread::scope(|scope| {
            let births = trash::hold_entry_births(&trash_dir);
            let _listening = trash::birth_waits::listen(&trash_dir, {
                let events = events.clone();
                move || {
                    let _ = events.send("waited");
                }
            });
            let (id, entry) = trash::reserve_entry(&trash_dir).unwrap();
            let by_id = scope.spawn({
                let events = events.clone();
                let (trash_dir, id) = (trash_dir.clone(), id.clone());
                let root = f.ws().root().to_path_buf();
                move || {
                    let answer = if restore {
                        let canon = root.canonicalize().unwrap();
                        trash::restore(&trash_dir, &root, &canon, &id).map(drop)
                    } else {
                        trash::purge_one(&trash_dir, &id)
                    };
                    let _ = events.send("done");
                    answer
                }
            });

            let first = event.recv_timeout(Duration::from_secs(30)).unwrap();
            assert_eq!(first, "waited", "restore {restore}: it did not wait");
            let intent = DeleteIntent::new(&id, "a.md", IntentMode::SameDevice);
            trash::write_intent(&entry, &intent).unwrap();
            trash::mark_in_flight(&entry, "a.md").unwrap();
            std::fs::write(entry.join(trash::PAYLOAD), "only copy").unwrap();
            trash::write_meta(&entry, "a.md", 9, false).unwrap();
            drop(births);
            let answer = by_id.join().unwrap();

            assert!(
                matches!(answer, Err(ChanError::TrashEntryNotFound(_))),
                "restore {restore}: {answer:?}"
            );
            assert!(
                entry.join(trash::INTENT_FILE).is_file(),
                "restore {restore}"
            );
            assert_eq!(
                std::fs::read(entry.join(trash::PAYLOAD)).ok().as_deref(),
                Some(&b"only copy"[..]),
                "restore {restore}"
            );
            assert!(!f.abs("a.md").exists(), "restore {restore}");
        });
    }
}

/// A file removed on a filesystem without a no-replace rename, interrupted
/// in the middle of its move into the entry, is found again at the next
/// open: at its name, or in one restorable entry, and never under a private
/// name nothing records. The fallback's arms are Unix's: elsewhere the
/// rename is always the native one.
#[cfg(unix)]
#[test]
fn an_interrupted_file_move_on_the_fallback_leaves_the_file_findable() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::plain();
    f.write("a.md", "unique");
    let (reservation, plan) = f.reserve_and_plan("a.md");
    let id = reservation.id().to_string();
    let arm = hooks::force(Arm::Link);
    hooks::at(Point::MoveDetached, || {
        panic!("interrupted with the file under a private name")
    });
    let _placed = removal_hooks::at(&f.abs("a.md"), Step::PayloadPlaced, || {
        panic!("interrupted with the file in its entry")
    });
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().remove_planned(&plan, reservation).is_ok()
    }));
    drop(arm);
    assert!(interrupted.is_err(), "the move ran to its end");

    let f = f.reopen();
    let root = names_in(&f.abs(""));
    assert!(
        !root.iter().any(|name| name.starts_with(".chan-write-")),
        "a private name holds the file: {root:?}"
    );
    let listed = f
        .ws()
        .trash_list()
        .unwrap()
        .into_iter()
        .filter(|entry| entry.id == id)
        .count();
    let visible = std::fs::read(f.abs("a.md")).ok();
    assert!(
        visible.as_deref() == Some(&b"unique"[..]) || listed == 1,
        "the file is neither at its name nor restorable: {root:?}, {listed} listed"
    );
    if listed == 1 {
        f.ws().trash_restore(&id).unwrap();
    }
    assert_eq!(std::fs::read(f.abs("a.md")).unwrap(), b"unique");
}

/// The longest name a folder can have, 255 bytes: what is left of it after
/// a cross-device removal takes the first free name beside it, shortened to
/// fit, both at the release and at the replay of a removal that never got
/// there; and the same for names of two-byte characters, cut between two of
/// them, with an extension, which is kept, and without one. Unix only: with
/// a 255-byte name the paths pass the length Windows takes without its long
/// path form.
#[cfg(unix)]
#[test]
fn a_remainder_of_a_longest_name_is_kept_beside_it_shortened() {
    let names = [
        ("a".repeat(255), format!("{} copy", "a".repeat(250))),
        (
            format!("{}ab.md", "\u{e9}".repeat(125)),
            format!("{} copy.md", "\u{e9}".repeat(123)),
        ),
        (
            format!("a{}", "\u{e9}".repeat(127)),
            format!("a{} copy", "\u{e9}".repeat(124)),
        ),
    ];
    for (replay, (leaf, kept)) in [false, true]
        .into_iter()
        .flat_map(|replay| names.iter().map(move |name| (replay, name)))
    {
        assert_eq!(leaf.len(), 255);
        let f = Fixture::forced();
        f.write(&format!("dir/{leaf}/file"), "base");
        let (mut issued, id) = f.publish(&format!("dir/{leaf}"));
        let hidden = f.tombstone("dir", &id);
        std::fs::write(hidden.join("late"), "late").unwrap();
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(check.extra, 1, "replay {replay}: {check:?}");
        f.remove_all(&mut issued, 1);

        let f = if replay {
            drop(issued);
            f.reopen()
        } else {
            let release = f.ws().release_leftovers(issued);
            assert_eq!(
                release.ok(),
                Some(RemovalRelease::KeptAs(format!("dir/{kept}")))
            );
            f
        };
        assert_eq!(
            names_in(&f.abs("dir")),
            std::slice::from_ref(kept),
            "replay {replay}"
        );
        assert_eq!(
            std::fs::read(f.abs(&format!("dir/{kept}/late"))).unwrap(),
            b"late",
            "replay {replay}"
        );
        assert!(intents(&f.trash()).is_empty(), "replay {replay}");
        f.ws().trash_restore(&id).unwrap();
        assert_eq!(
            std::fs::read(f.abs(&format!("dir/{leaf}/file"))).unwrap(),
            b"base",
            "replay {replay}"
        );
    }
}

/// The trash folder is synced once a reservation makes its entry in it, and
/// before the entry's intent is written, so the entry the intent sits in
/// does not rest on a later sync of something else.
#[cfg(unix)]
#[test]
fn a_reservation_syncs_the_trash_folder_before_it_writes_its_intent() {
    use crate::fs_ops::durability_hooks::{self, node, Op};
    use std::sync::Mutex;
    let f = Fixture::plain();
    f.write("a.md", "alpha");
    let trash_dir = f.trash();
    std::fs::create_dir_all(&trash_dir).unwrap();
    let trash_node = node(&trash_dir).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observing = durability_hooks::observe({
        let seen = Arc::clone(&seen);
        let trash_dir = trash_dir.clone();
        move |op| {
            if *op == Op::SyncDir(trash_node) {
                let entries = entry_dirs(&trash_dir).len();
                seen.lock()
                    .unwrap()
                    .push((entries, intents(&trash_dir).len()));
            }
            Ok(())
        }
    });
    let reservation = f.ws().reserve_removal("a.md").unwrap();
    drop(observing);
    assert_eq!(
        *seen.lock().unwrap(),
        [(1, 0)],
        "the trash folder was not synced between the entry and its intent"
    );
    f.ws().discard_removal(reservation).unwrap();
}

/// A trash folder that is missing is made, and the folder above it synced,
/// before the folder itself is synced with the new entry in it.
#[cfg(unix)]
#[test]
fn a_reservation_makes_a_missing_trash_folder_durably() {
    use crate::fs_ops::durability_hooks::{self, node, Op};
    use std::sync::Mutex;
    let f = Fixture::plain();
    f.write("a.md", "alpha");
    let trash_dir = f.trash();
    if trash_dir.exists() {
        std::fs::remove_dir_all(&trash_dir).unwrap();
    }
    let above = node(trash_dir.parent().unwrap()).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observing = durability_hooks::observe({
        let seen = Arc::clone(&seen);
        let trash_dir = trash_dir.clone();
        move |op| {
            if let Op::SyncDir(synced) = op {
                let trash_now = node(&trash_dir).ok();
                if *synced == above || Some(*synced) == trash_now {
                    let what = if *synced == above { "above" } else { "trash" };
                    seen.lock().unwrap().push((what, intents(&trash_dir).len()));
                }
            }
            Ok(())
        }
    });
    let reservation = f.ws().reserve_removal("a.md").unwrap();
    drop(observing);
    assert_eq!(*seen.lock().unwrap(), [("above", 0), ("trash", 0)]);
    f.ws().discard_removal(reservation).unwrap();
}

/// A sync of the trash folder that fails fails the reservation, with the
/// new entry removed and the source where it was.
#[cfg(unix)]
#[test]
fn a_failed_sync_of_the_trash_folder_fails_the_reservation() {
    use crate::fs_ops::durability_hooks::{self, node, Op};
    let f = Fixture::plain();
    f.write("a.md", "alpha");
    let trash_dir = f.trash();
    std::fs::create_dir_all(&trash_dir).unwrap();
    let trash_node = node(&trash_dir).unwrap();
    let failing = durability_hooks::observe(move |op| {
        if *op == Op::SyncDir(trash_node) {
            return Err(std::io::Error::other("injected trash folder sync failure"));
        }
        Ok(())
    });
    let reserved = f.ws().reserve_removal("a.md");
    drop(failing);
    assert!(reserved.is_err(), "{reserved:?}");
    assert!(entry_dirs(&trash_dir).is_empty());
    assert_eq!(std::fs::read(f.abs("a.md")).unwrap(), b"alpha");
}

/// A process that dies inside the atomic write of `staged.json` leaves the
/// write's temporary beside the intent, with the stage complete and the
/// source in place: the next open discards the entry and the stage.
#[test]
fn an_interrupted_write_of_staged_json_is_reclaimed_with_its_stage() {
    let f = Fixture::forced();
    let before = f.seed_folder("dir/notes");
    let (plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    let entry = f.trash().join(&id);
    let stage = f.staging().join(&id);
    drop((plan, staged));
    std::fs::rename(
        entry.join(trash::STAGED_FILE),
        entry.join(".chan-write-ABCDEFGH01234567"),
    )
    .unwrap();
    assert!(stage.join("payload/a.md").is_file());

    let f = f.reopen();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert!(!entry.exists(), "{:?}", names_in(&entry));
    assert!(!stage.exists());
}

/// The same for a process that dies inside the write of the marker at the
/// reservation.
#[test]
fn an_interrupted_write_of_the_marker_is_discarded_at_open() {
    let f = Fixture::plain();
    f.write("dir/a.md", "alpha");
    let reservation = f.ws().reserve_removal("dir/a.md").unwrap();
    let entry = f.trash().join(reservation.id());
    drop(reservation);
    std::fs::rename(
        entry.join("recover-me.txt"),
        entry.join(".chan-write-aB3dE6gH9jK2mN5p"),
    )
    .unwrap();

    let f = f.reopen();
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(!entry.exists(), "{:?}", names_in(&entry));
    assert_eq!(f.ws().trash_empty().unwrap().kept_for_recovery, 0);
}

/// Only the exact name an atomic write gives its temporary, on a regular
/// file, is taken for one: an entry holding any other name, or a folder
/// with that name, is kept with its intent at the next open.
#[test]
fn an_entry_holding_any_other_name_is_kept_at_open() {
    for (name, folder) in [
        (".chan-write-ABCDEFGH0123456", false),
        (".chan-write-ABCDEFGH012345678", false),
        (".chan-write-ABCDEFGH0123456.", false),
        (".chan-write-new-1a2b-0000000000000001", false),
        (".chan-write-ABCDEFGH01234567", true),
    ] {
        let f = Fixture::plain();
        f.write("dir/a.md", "alpha");
        let reservation = f.ws().reserve_removal("dir/a.md").unwrap();
        let entry = f.trash().join(reservation.id());
        drop(reservation);
        if folder {
            std::fs::create_dir(entry.join(name)).unwrap();
        } else {
            std::fs::write(entry.join(name), "kept").unwrap();
        }

        let f = f.reopen();
        assert!(entry.join(name).exists(), "{name}");
        assert!(entry.join(trash::INTENT_FILE).is_file(), "{name}");
        assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    }
}

/// Forgetting `notes` leaves `Notes/b.md` in the graph and the index, where
/// the filesystem tells the two names apart.
#[test]
fn forgetting_a_folder_keeps_a_sibling_that_differs_only_in_case() {
    let probe = TempDir::new().unwrap();
    std::fs::write(probe.path().join("case"), "").unwrap();
    if probe.path().join("CASE").exists() {
        eprintln!("SKIPPED: this filesystem does not tell names apart by case");
        return;
    }
    let f = Fixture::indexed(&["Notes/b.md"]);
    assert!(f
        .ws()
        .graph()
        .unwrap()
        .files()
        .unwrap()
        .contains(&"Notes/b.md".to_string()));
    f.remove_now("notes");
    let forgot = f
        .ws()
        .forget_removed("notes", Instant::now() + Duration::from_secs(5));
    assert_eq!(
        forgot,
        ForgetRemoved {
            graph: Forgot::Done,
            index: Forgot::Done
        }
    );
    assert_eq!(
        sorted(f.ws().graph().unwrap().files().unwrap()),
        ["Notes/b.md", "kept.md"]
    );
    assert_eq!(
        sorted(f.ws().indexed_paths().unwrap()),
        ["Notes/b.md", "kept.md"]
    );
}

/// Forgetting `notes` leaves `notes2/x.md`, whose path begins with the same
/// letters, in the graph and the index.
#[test]
fn forgetting_a_folder_keeps_a_sibling_whose_name_extends_it() {
    let f = Fixture::indexed(&["notes2/x.md"]);
    f.remove_now("notes");
    let forgot = f
        .ws()
        .forget_removed("notes", Instant::now() + Duration::from_secs(5));
    assert_eq!(
        forgot,
        ForgetRemoved {
            graph: Forgot::Done,
            index: Forgot::Done
        }
    );
    assert_eq!(
        sorted(f.ws().graph().unwrap().files().unwrap()),
        ["kept.md", "notes2/x.md"]
    );
    assert_eq!(
        sorted(f.ws().indexed_paths().unwrap()),
        ["kept.md", "notes2/x.md"]
    );
}

/// A reservation the device probe has not proven is refused by
/// `remove_planned`, even with a plan of its source, before anything moves,
/// and its entry is discarded.
#[test]
fn an_unproven_reservation_is_refused_by_remove_planned() {
    let f = Fixture::plain();
    f.write("dir/a.md", "alpha");
    let (proven, plan) = f.reserve_and_plan("dir/a.md");
    assert_eq!(
        proven.mode(),
        RemovalMode::SameDevice,
        "the root and the trash share no device here: nothing to prove"
    );
    let unproven = f.ws().reserve_removal("dir/a.md").unwrap();
    assert_eq!(unproven.mode(), RemovalMode::SameDevice);
    let entry = f.trash().join(unproven.id());
    let Err(failure) = f.ws().remove_planned(&plan, unproven) else {
        panic!("an unproven reservation was issued");
    };
    assert!(matches!(failure.error, ChanError::Io(_)), "{failure:?}");
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(!entry.exists());
    f.ws().discard_removal(proven).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// Another file put at a planned file's name after the checks goes into the
/// entry, is judged there by its identity, and goes back to the name; the
/// planned file, moved aside by the other program, stays where it put it.
#[test]
fn another_file_put_at_a_planned_file_goes_back() {
    let f = Fixture::plain();
    f.write("dir/a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    let _swap = removal_hooks::at(&f.abs("dir/a.md"), Step::Checked, {
        let (path, old) = (f.abs("dir/a.md"), f.abs("dir/a-old.md"));
        move || {
            std::fs::rename(&path, &old).unwrap();
            std::fs::write(&path, "theirs").unwrap();
        }
    });
    let Err(failure) = f.ws().remove_planned(&plan, reservation) else {
        panic!("another file was removed in the planned file's place");
    };
    assert!(
        matches!(
            failure.error,
            ChanError::WriteConflict {
                current_mtime_ns: None
            }
        ),
        "{failure:?}"
    );
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"theirs");
    assert_eq!(std::fs::read(f.abs("dir/a-old.md")).unwrap(), b"alpha");
    assert!(entry_dirs(&f.trash()).is_empty());
    assert!(names_in(&f.abs("dir"))
        .iter()
        .all(|name| !name.starts_with(trash::TOMBSTONE_PREFIX)));
}

/// Staging and publishing a cross-device removal sweep nothing: an expired
/// entry planted after the reservation outlives both.
#[test]
fn staging_and_publishing_sweep_no_expired_entry() {
    let f = Fixture::forced();
    f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let expired = plant_expired(&f.trash(), "0000000000000000001");
    let staged = f.ws().stage_removal(&plan, reservation, &|| false).unwrap();
    assert!(expired.join("meta.json").exists(), "staging swept");
    let issued = f.ws().remove_staged(&plan, staged).unwrap();
    assert!(expired.join("meta.json").exists(), "publishing swept");
    drop(issued);
}

/// A removal whose trash is on another filesystem than its source, restored
/// from there: the rename back is refused, and the copy that stands in for
/// it brings the folder back with its symlink a symlink, its folders' and
/// files' permission bits, and the payload removed only then.
#[cfg(unix)]
#[test]
fn a_restore_across_two_filesystems_brings_back_links_and_modes() {
    use std::os::unix::fs::{symlink, MetadataExt as _};
    let device = |path: &Path| std::fs::metadata(path).unwrap().dev();
    let config = TempDir::new().unwrap();
    let Ok(root) = tempfile::tempdir_in("/dev/shm") else {
        eprintln!("SKIPPED: /dev/shm takes no folder here, so no second filesystem is known");
        return;
    };
    if device(config.path()) == device(root.path()) {
        eprintln!("SKIPPED: the temporary folder and /dev/shm are one filesystem here");
        return;
    }
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(root.path()).unwrap();
    let f = Fixture::opened(library, root, config, false);
    f.write("notes/private/x", "stable");
    f.write("notes/run.sh", "#!/bin/sh\n");
    set_mode(&f.abs("notes/run.sh"), 0o755);
    set_mode(&f.abs("notes/private"), 0o700);
    symlink("private/x", f.abs("notes/link")).unwrap();

    let (reservation, plan) = f.reserve_and_plan("notes");
    assert_eq!(reservation.mode(), RemovalMode::CrossDevice);
    let staged = f.ws().stage_removal(&plan, reservation, &|| false).unwrap();
    let id = staged.trash_id().to_string();
    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    let entry = f.trash().join(&id);
    assert_ne!(device(&f.abs("")), device(&entry.join("payload")));
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 5, "{check:?}");
    f.remove_all(&mut issued, 1);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );

    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("notes/private/x")).unwrap(), b"stable");
    assert_eq!(
        link_target(&f.abs("notes/link")),
        Some("private/x".into()),
        "the symlink did not come back as one"
    );
    assert_eq!(
        (
            mode_of(&f.abs("notes/private")),
            mode_of(&f.abs("notes/run.sh"))
        ),
        (0o700, 0o755)
    );
    assert!(
        !entry.join("payload").exists(),
        "the payload outlived its restore"
    );
}

/// Another file renamed onto the name of a file the stage copied is not
/// that file: the check finds it uncertain, never drifted, so no copy again
/// puts its bytes over the copy, which keeps the original's; the new file
/// stays, visible, beside the entry.
#[test]
fn a_file_put_in_place_of_a_copied_one_is_left_and_the_copy_keeps_the_original() {
    let f = Fixture::forced();
    f.write("dir/a", "original");
    let (mut issued, id) = f.publish("dir");
    let hidden = f.tombstone("", &id);
    let copy = f.trash().join(&id).join("payload/a");
    f.write("new", "fresh");
    std::fs::rename(f.abs("new"), hidden.join("a")).unwrap();

    let first = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        first,
        RemovalCheck {
            verified: 1,
            drifted: 0,
            uncertain: 1,
            extra: 0
        }
    );
    let second = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!(second, first);
    assert_eq!(std::fs::read(&copy).unwrap(), b"original");
    f.remove_all(&mut issued, 1);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir copy".into())
    );
    assert_eq!(std::fs::read(f.abs("dir copy/a")).unwrap(), b"fresh");
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/a")).unwrap(), b"original");
}

/// A file another program makes at a name whose original a batch already
/// removed is not the entry: a check made again counts the entry as gone
/// and the new file as extra, a copy again leaves the copy of the removed
/// original, the only one by then, as it is, the batches end, and the new
/// file stays, visible.
#[test]
fn a_file_made_at_a_removed_name_is_left_and_the_copy_of_the_removed_one_kept() {
    let f = Fixture::forced();
    let before = f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 4, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    for _ in 0..10 {
        if !hidden.join("sub/b.md").exists() {
            break;
        }
        f.ws().remove_verified(&mut issued, 1).unwrap();
    }
    assert!(!hidden.join("sub/b.md").exists(), "sub/b.md never went");
    assert!(hidden.join("sub").is_dir());
    let copy = f.trash().join(&id).join("payload/sub/b.md");
    assert_eq!(std::fs::read(&copy).unwrap(), b"bravo!");

    std::fs::write(hidden.join("sub/b.md"), "another program's new file").unwrap();
    backdate(&hidden.join("sub/b.md"));
    let again = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        again,
        RemovalCheck {
            verified: 4,
            drifted: 0,
            uncertain: 0,
            extra: 1
        }
    );
    let recopied = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!(recopied, again);
    assert_eq!(std::fs::read(&copy).unwrap(), b"bravo!");
    f.remove_all(&mut issued, 8);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(
        files_below(&f.abs("dir/notes copy")),
        BTreeMap::from([
            ("sub".to_string(), b"/".to_vec()),
            (
                "sub/b.md".to_string(),
                b"another program's new file".to_vec()
            ),
        ])
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A copied file written in place is drifted; another file renamed onto its
/// name after that check is not the file a copy again was promised: the
/// handle the copy again opens is another file, so nothing is copied, the
/// copy keeps the original's bytes and the new file stays, visible.
#[test]
fn a_file_replaced_after_its_check_is_not_copied_again_over_the_copy() {
    let f = Fixture::forced();
    f.write("dir/a", "original");
    let (mut issued, id) = f.publish("dir");
    let hidden = f.tombstone("", &id);
    let copy = f.trash().join(&id).join("payload/a");
    std::fs::write(hidden.join("a"), "original, written in place").unwrap();
    backdate(&hidden.join("a"));
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.drifted, check.uncertain), (1, 0), "{check:?}");

    f.write("new", "fresh");
    std::fs::rename(f.abs("new"), hidden.join("a")).unwrap();
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!(
        (check.verified, check.drifted, check.uncertain),
        (1, 0, 1),
        "{check:?}"
    );
    assert_eq!(std::fs::read(&copy).unwrap(), b"original");
    f.remove_all(&mut issued, 1);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir copy".into())
    );
    assert_eq!(std::fs::read(f.abs("dir copy/a")).unwrap(), b"fresh");
}

/// A file's copy whose `meta.json` is refused goes back from the entry into
/// its stage by a rename to a name the removal owns, on a filesystem
/// without a no-replace rename too: it passes under no private name in the
/// entry, where an interrupted move would leave it for no replay to find.
#[cfg(unix)]
#[test]
fn a_refused_meta_on_the_fallback_sends_a_files_copy_back_under_no_private_name() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::forced();
    f.write("dir/a.md", "alpha");
    let (plan, staged) = f.stage("dir/a.md");
    let id = staged.trash_id().to_string();
    let entry = f.trash().join(&id);
    let stage = f.staging().join(&id);
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let arm = hooks::force(Arm::Link);
    // Every move of a file on the fallback passes this point, the source's
    // own way back to its name included, with the entry holding no copy any
    // more: a hook runs once, so one is set for each such move.
    for _ in 0..4 {
        hooks::at(Point::MoveDetached, {
            let entry = entry.clone();
            move || {
                let private = names_in(&entry)
                    .into_iter()
                    .any(|name| name.starts_with(".chan-write-"));
                assert!(!private, "the copy is under a private name in its entry");
                Ok(())
            }
        });
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws()
            .remove_staged(&plan, staged)
            .map(drop)
            .map_err(|failure| failure.content)
    }));
    drop(arm);
    assert!(
        outcome.is_ok(),
        "the copy went back by way of a private name"
    );
    assert_eq!(outcome.unwrap(), Err(RemovalContent::InPlace));
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert_eq!(std::fs::read(stage.join("payload")).unwrap(), b"alpha");
    assert!(!entry.exists(), "{:?}", names_in(&entry));
    assert!(hidden_names(&f.abs("dir")).is_empty());
}

/// A planned file whose `meta.json` is refused goes back from its entry to
/// its name, on a filesystem without a no-replace rename too, under no
/// private name: an interrupt on the way leaves it at a visible name or in
/// the trash, never under a name of the writer's that nothing records.
#[cfg(unix)]
#[test]
fn a_planned_file_sent_back_on_the_fallback_passes_under_no_private_name() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::plain();
    f.write("dir/a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    let id = reservation.id().to_string();
    let entry = f.trash().join(&id);
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let arm = hooks::force(Arm::Link);
    hooks::at(Point::MoveDetached, || {
        panic!("interrupted with the file under a private name")
    });
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws()
            .remove_planned(&plan, reservation)
            .map(drop)
            .map_err(|failure| failure.content)
    }));
    drop(arm);

    let f = f.reopen();
    for folder in [f.abs("dir"), entry] {
        let names = if folder.is_dir() {
            names_in(&folder)
        } else {
            Vec::new()
        };
        assert!(
            names.iter().all(|name| !name.starts_with(".chan-write-")),
            "a private name holds the file: {names:?}"
        );
    }
    let listed = f.ws().trash_list().unwrap().iter().any(|e| e.id == id);
    let visible = std::fs::read(f.abs("dir/a.md")).ok();
    assert!(
        visible.as_deref() == Some(&b"alpha"[..]) || listed,
        "the file is neither at its name nor in the trash"
    );
    assert!(
        matches!(outcome, Ok(Err(RemovalContent::InPlace))),
        "the move back did not end in place: {outcome:?}"
    );
}

/// What is left of a file removed alone gets its visible name, on a
/// filesystem without a no-replace rename too, under no private name: its
/// bytes, which another program wrote after the copy and which are in no
/// copy, end at a visible name, or the delete keeps its intent, whether or
/// not the release is cut short.
#[cfg(unix)]
#[test]
fn a_release_on_the_fallback_keeps_the_newer_bytes_of_a_lone_file_findable() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::forced();
    f.write("a.md", "copied");
    let (issued, id) = f.publish("a.md");
    let hidden = f.tombstone("", &id);
    std::fs::write(&hidden, "newer bytes").unwrap();
    backdate(&hidden);

    let arm = hooks::force(Arm::Link);
    hooks::at(Point::MoveDetached, || {
        panic!("interrupted with the remainder under a private name")
    });
    let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().release_leftovers(issued).ok()
    }));
    drop(arm);

    let f = f.reopen();
    let root = names_in(&f.abs(""));
    let visible = root
        .iter()
        .filter(|name| !name.starts_with('.'))
        .any(|name| std::fs::read(f.abs(name)).ok().as_deref() == Some(&b"newer bytes"[..]));
    assert!(
        visible || !intents(&f.trash()).is_empty(),
        "the newer bytes are only under a private name: {root:?}"
    );
    assert!(
        matches!(released, Ok(Some(RemovalRelease::KeptAs(_)))),
        "{released:?}"
    );
    assert_eq!(std::fs::read(f.abs("a copy.md")).unwrap(), b"newer bytes");
}

/// A delete killed with its file under the hidden name, and then killed
/// again while the replay puts the file back on a filesystem without a
/// no-replace rename: the file is at a visible name, or under the hidden
/// name with its intent kept, never only under a private name with the
/// entry and the stage that held its copy discarded.
#[cfg(unix)]
#[test]
fn a_put_back_cut_short_after_a_kill_at_the_hidden_name_loses_nothing() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::forced();
    f.write("dir/a.md", "alpha");
    let (plan, staged) = f.stage("dir/a.md");
    let _kill = removal_hooks::at(&f.abs("dir/a.md"), Step::Tombstoned, || {
        panic!("killed at the hidden name")
    });
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().remove_staged(&plan, staged).is_ok()
    }));
    assert!(killed.is_err(), "the removal ran past its kill");
    assert_eq!(hidden_names(&f.abs("dir")).len(), 1);

    let arm = hooks::force(Arm::Link);
    hooks::at(Point::MoveDetached, || {
        panic!("killed with the file under a private name")
    });
    let replayed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        trash::replay_intents(&f.trash(), &f.staging(), &f.workspace.fs).len()
    }));
    drop(arm);

    let f = f.reopen();
    let dir = names_in(&f.abs("dir"));
    assert!(
        dir.iter().all(|name| !name.starts_with(".chan-write-")),
        "a private name holds the file: {dir:?}"
    );
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(replayed.is_ok(), "the put back was cut short");
    assert!(intents(&f.trash()).is_empty());
}

/// A finished delete of a file that has another name of its own, a hard
/// link the user made beside it, replayed after a kill that left its intent
/// with its `meta.json` landed, and with the source's name taken again: the
/// payload is the deleted file, not one a refused delete put back, and the
/// entry stays in the trash, listed and whole.
#[cfg(unix)]
#[test]
fn a_finished_delete_of_a_hard_linked_file_stays_in_the_trash() {
    let f = Fixture::plain();
    f.write("a.md", "linked bytes");
    std::fs::hard_link(f.abs("a.md"), f.abs("a copy.md")).unwrap();
    let (reservation, plan) = f.reserve_and_plan("a.md");
    let id = reservation.id().to_string();
    let _killed = removal_hooks::at(&f.abs("a.md"), Step::MetaPublished, || {
        panic!("killed with meta.json landed")
    });
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().remove_planned(&plan, reservation).is_ok()
    }));
    assert!(interrupted.is_err(), "the delete ran past its kill");
    std::fs::write(f.abs("a.md"), "a new file").unwrap();

    let f = f.reopen();
    let entry = f.trash().join(&id);
    assert_eq!(
        std::fs::read(entry.join("payload")).ok().as_deref(),
        Some(&b"linked bytes"[..]),
        "the finished delete lost its payload"
    );
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(f.listed(&id).original_path, "a.md");
}

/// A file of the source named as the writer names a temporary is copied,
/// listed in the manifest, checked and removed like any other, and its
/// copy, the only one by then, outlives the replay of a removal that was
/// never released.
#[test]
fn the_replay_keeps_a_copied_file_named_as_the_writer_names_a_temporary() {
    let f = Fixture::forced();
    let name = ".chan-write-new-1a2b-0000000000000001";
    f.write(&format!("dir/{name}"), "only copy");
    let (mut issued, id) = f.publish("dir");
    let copy = f.trash().join(&id).join("payload").join(name);
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 2, "{check:?}");
    f.remove_all(&mut issued, 1);
    assert!(!f.tombstone("", &id).exists());
    assert_eq!(std::fs::read(&copy).unwrap(), b"only copy");
    drop(issued);

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(
        std::fs::read(&copy).ok().as_deref(),
        Some(&b"only copy"[..]),
        "the replay removed a copy the manifest lists"
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(
        std::fs::read(f.abs(&format!("dir/{name}"))).unwrap(),
        b"only copy"
    );
}

/// The replay removes what a copy again left beside the copies by the
/// removal's own prefix, and only names the manifest does not list: a file
/// of the source with such a name keeps its copy, and a file named as the
/// writer names a temporary, which is no temporary of this removal, stays.
#[test]
fn the_replay_removes_the_temporaries_of_its_own_prefix_and_no_listed_name() {
    let f = Fixture::forced();
    f.seed_folder("dir/notes");
    let mut reservation = f.ws().reserve_removal("dir/notes").unwrap();
    let id = reservation.id().to_string();
    let prefix = format!("{}{id}.recopy-", trash::TOMBSTONE_PREFIX);
    f.write(&format!("dir/notes/sub/{prefix}1"), "a file of the source");
    let plan = f.ws().plan_removal(&mut reservation, &|| false).unwrap();
    let staged = f.ws().stage_removal(&plan, reservation, &|| false).unwrap();
    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 5, "{check:?}");
    f.remove_all(&mut issued, usize::MAX);
    drop(issued);

    let entry = f.trash().join(&id);
    let listed = entry.join(format!("payload/sub/{prefix}1"));
    let debris = [
        entry.join(format!("{prefix}0")),
        entry.join(format!("payload/{prefix}1")),
        entry.join(format!("payload/sub/{prefix}3")),
    ];
    let foreign = entry.join("payload/.chan-write-new-1a2b-0000000000000002");
    for path in debris.iter().chain([&foreign]) {
        std::fs::write(path, "torn").unwrap();
    }

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(
        std::fs::read(&listed).ok().as_deref(),
        Some(&b"a file of the source"[..]),
        "the replay removed a copy the manifest lists"
    );
    assert!(foreign.is_file(), "a name of another prefix was removed");
    for path in &debris {
        assert!(!path.exists(), "{} is left", path.display());
    }
}

/// A stage whose `payload` is no longer the entry the copy made is refused
/// before anything moves, for a folder and for a file: the source stays at
/// its name, the entry is discarded and the stage is left as it was found.
#[test]
fn a_stage_whose_payload_was_replaced_is_refused_with_nothing_moved() {
    for rel in ["dir/notes", "dir/notes/a.md"] {
        let f = Fixture::forced();
        let before = f.seed_folder("dir/notes");
        let (plan, staged) = f.stage(rel);
        let stage = f.staging().join(staged.trash_id());
        let payload = stage.join("payload");
        std::fs::rename(&payload, stage.join("moved")).unwrap();
        if plan.is_folder() {
            std::fs::create_dir(&payload).unwrap();
        } else {
            std::fs::write(&payload, "alpha").unwrap();
        }
        let moved = Arc::new(AtomicBool::new(false));
        let _hook = removal_hooks::at(&f.abs(rel), Step::Tombstoned, {
            let moved = Arc::clone(&moved);
            move || moved.store(true, Ordering::SeqCst)
        });

        let Err(failure) = f.ws().remove_staged(&plan, staged) else {
            panic!("{rel}: a stage that was replaced was published");
        };
        assert!(
            !moved.load(Ordering::SeqCst),
            "{rel}: the source took its hidden name before the stage was refused"
        );
        assert!(
            matches!(
                failure.error,
                ChanError::WriteConflict {
                    current_mtime_ns: None
                }
            ),
            "{rel}: {failure:?}"
        );
        assert_eq!(failure.content, RemovalContent::InPlace, "{rel}");
        assert_eq!(files_below(&f.abs("dir/notes")), before, "{rel}");
        assert!(hidden_names(&f.abs("dir")).is_empty(), "{rel}");
        assert!(hidden_names(&f.abs("dir/notes")).is_empty(), "{rel}");
        assert!(entry_dirs(&f.trash()).is_empty(), "{rel}");
        assert!(stage.join("moved").exists(), "{rel}");
    }
}

/// A stage's `payload` replaced after the stage was judged, while the
/// source takes its hidden name, is moved into the entry by the rename and
/// judged there: it is not the copy, so it goes back into the stage, the
/// source back to its name, and nothing is published.
#[test]
fn a_payload_replaced_after_its_stage_was_judged_is_sent_back_from_the_entry() {
    for rel in ["dir/notes", "dir/notes/a.md"] {
        let f = Fixture::forced();
        let before = f.seed_folder("dir/notes");
        let (plan, staged) = f.stage(rel);
        let stage = f.staging().join(staged.trash_id());
        let _swap = removal_hooks::at(&f.abs(rel), Step::Tombstoned, {
            let (stage, folder) = (stage.clone(), plan.is_folder());
            move || {
                let payload = stage.join("payload");
                std::fs::rename(&payload, stage.join("moved")).unwrap();
                if folder {
                    std::fs::create_dir(&payload).unwrap();
                } else {
                    std::fs::write(&payload, "alpha").unwrap();
                }
            }
        });
        let Err(failure) = f.ws().remove_staged(&plan, staged) else {
            panic!("{rel}: a payload that was replaced was published");
        };
        assert!(
            matches!(
                failure.error,
                ChanError::WriteConflict {
                    current_mtime_ns: None
                }
            ),
            "{rel}: {failure:?}"
        );
        assert_eq!(failure.content, RemovalContent::InPlace, "{rel}");
        assert_eq!(files_below(&f.abs("dir/notes")), before, "{rel}");
        assert!(hidden_names(&f.abs("dir")).is_empty(), "{rel}");
        assert!(hidden_names(&f.abs("dir/notes")).is_empty(), "{rel}");
        assert!(entry_dirs(&f.trash()).is_empty(), "{rel}");
        assert_eq!(names_in(&stage), ["moved", "payload"], "{rel}");
    }
}

/// How a folder's copy leaves the payload in
/// [`a_folder_whose_copy_the_payload_lacks_is_left`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum LostCopy {
    /// Removed before the check.
    BeforeCheck,
    /// Removed after the check, before the batches.
    AfterCheck,
    /// Another folder in its place before the check.
    Replaced,
}

/// An original folder goes only while the payload holds, at its path, the
/// folder the stage made for it: one whose copy is gone, or is another
/// folder, is uncertain at the check, and one whose copy goes after the
/// check is left by the removal's own look before its `rmdir`. Either way
/// the folder stays, visible, and nothing restores without it.
#[test]
fn a_folder_whose_copy_the_payload_lacks_is_left() {
    for lost in [
        LostCopy::BeforeCheck,
        LostCopy::AfterCheck,
        LostCopy::Replaced,
    ] {
        let f = Fixture::forced();
        std::fs::create_dir_all(f.abs("dir/sub")).unwrap();
        let (mut issued, id) = f.publish("dir");
        let payload = f.trash().join(&id).join("payload");
        let lose = || {
            if lost == LostCopy::Replaced {
                std::fs::create_dir(payload.join("other")).unwrap();
                std::fs::remove_dir(payload.join("sub")).unwrap();
                std::fs::rename(payload.join("other"), payload.join("sub")).unwrap();
            } else {
                std::fs::remove_dir(payload.join("sub")).unwrap();
            }
        };
        let uncertain = usize::from(lost != LostCopy::AfterCheck);
        if uncertain == 1 {
            lose();
        }
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(
            (check.verified, check.uncertain),
            (2 - uncertain, uncertain),
            "{lost:?}: {check:?}"
        );
        if uncertain == 0 {
            lose();
        }
        f.remove_all(&mut issued, 1);
        assert_eq!(
            f.ws().release_leftovers(issued).unwrap(),
            RemovalRelease::KeptAs("dir copy".into()),
            "{lost:?}"
        );
        assert!(f.abs("dir copy/sub").is_dir(), "{lost:?}");
    }
}

/// A symlink is the one copied only while its target is the same string:
/// `x/` is an equal path to `x` and another target, which names no regular
/// file. A link changed to it, or to any other target, before the check is
/// uncertain, and one changed after the check is left by the removal's own
/// look; the link stays, visible, and its copy keeps the target copied.
#[cfg(unix)]
#[test]
fn a_link_whose_target_is_another_string_is_left_though_it_is_an_equal_path() {
    use std::os::unix::fs::symlink;
    for (target, before_check) in [("x/", false), ("x/", true), ("y", false)] {
        let f = Fixture::forced();
        f.write("dir/x", "ordinary file");
        symlink("x", f.abs("dir/link")).unwrap();
        let (mut issued, id) = f.publish("dir");
        let link = f.tombstone("", &id).join("link");
        let change = || {
            std::fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
        };
        if before_check {
            change();
        }
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(
            (check.verified, check.uncertain),
            (3 - usize::from(before_check), usize::from(before_check)),
            "{target} {before_check}: {check:?}"
        );
        if !before_check {
            change();
        }
        f.remove_all(&mut issued, 1);
        assert_eq!(
            f.ws().release_leftovers(issued).unwrap(),
            RemovalRelease::KeptAs("dir copy".into()),
            "{target} {before_check}"
        );
        assert_eq!(
            link_target(&f.abs("dir copy/link")),
            Some(target.into()),
            "{target} {before_check}"
        );
        assert_eq!(
            link_target(&f.trash().join(&id).join("payload/link")),
            Some("x".into()),
            "{target} {before_check}"
        );
    }
}

/// Publish the removal of `dir`, which holds the one file `a`, copy that
/// file again once another program wrote it longer, remove the original,
/// and set the deletion time its `meta.json` records an hour back. Answers
/// the removal, its trash id and that time.
fn copied_again_longer(f: &Fixture) -> (RemovalIssued, String, i64) {
    f.write("dir/a", "a");
    let (mut issued, id) = f.publish("dir");
    let a = f.tombstone("", &id).join("a");
    std::fs::write(&a, "longer").unwrap();
    backdate(&a);
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.drifted, 1, "{check:?}");
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 2, "{check:?}");
    f.remove_all(&mut issued, 1);

    let meta_path = f.trash().join(&id).join("meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    let deleted_at = trash::now_secs() - 3_600;
    meta["deleted_at"] = deleted_at.into();
    std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
    (issued, id, deleted_at)
}

/// A removal dropped after a copy again changed the size of its payload,
/// replayed: the entry is listed with the size the payload holds and the
/// deletion time it had.
#[test]
fn the_replay_writes_the_size_a_copy_again_left_and_keeps_the_deletion_time() {
    let f = Fixture::forced();
    let (issued, id, deleted_at) = copied_again_longer(&f);
    drop(issued);

    let f = f.reopen();
    assert_eq!(
        std::fs::read(f.trash().join(&id).join("payload/a")).unwrap(),
        b"longer"
    );
    let listed = f.listed(&id);
    assert_eq!(
        (
            listed.size,
            listed.deleted_at,
            listed.is_dir,
            listed.original_path.as_str()
        ),
        (6, deleted_at, true, "dir")
    );
}

/// A replay that cannot write the payload's size keeps the delete in
/// flight, unlisted, and the next open writes it and ends the delete.
#[test]
fn a_replay_that_cannot_write_the_size_keeps_the_delete_in_flight() {
    let f = Fixture::forced();
    let (issued, id, deleted_at) = copied_again_longer(&f);
    drop(issued);

    trash::inject_test_meta_write_failure(&f.trash(), None);
    let f = f.reopen();
    assert_eq!(
        intents(&f.trash()).len(),
        1,
        "the delete ended with the size its meta.json records wrong"
    );
    assert!(f.ws().trash_list().unwrap().iter().all(|e| e.id != id));
    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    let listed = f.listed(&id);
    assert_eq!((listed.size, listed.deleted_at), (6, deleted_at));
}

/// A published removal that was never checked nor released, replayed: every
/// original that checks out is removed, the hidden name with them, nothing
/// is left beside the source's name, the marker and the intent are gone,
/// and the entry lists and restores whole.
#[test]
fn the_replay_of_a_published_removal_removes_its_checked_original_whole() {
    let f = Fixture::forced();
    let before = f.seed_folder("dir/notes");
    f.write("dir/a.md", "alpha");
    let (issued, id) = f.publish("dir/notes");
    drop(issued);
    let entry = f.trash().join(&id);
    assert!(entry.join("recover-me.txt").is_file());

    let f = f.reopen();
    assert_eq!(names_in(&f.abs("dir")), ["a.md"]);
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(
        names_in(&entry),
        ["meta.json", "payload", "staged.json"],
        "the marker outlived the replay"
    );
    let listed = f.listed(&id);
    assert_eq!((listed.is_dir, listed.size), (true, 11));
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A removal killed with its copy placed and no `meta.json`, replayed: the
/// `meta.json` the replay writes says what the payload is, a folder with
/// the summed lengths of its files or a file with its length, and where it
/// came from.
#[test]
fn the_replay_writes_a_missing_meta_from_what_the_payload_holds() {
    for (rel, is_dir, size) in [("dir/notes", true, 11), ("dir/notes/a.md", false, 5)] {
        let f = Fixture::forced();
        f.seed_folder("dir/notes");
        let (plan, staged) = f.stage(rel);
        let id = staged.trash_id().to_string();
        let _kill = removal_hooks::at(&f.abs(rel), Step::PayloadPlaced, || {
            panic!("killed with the copy placed and no meta.json")
        });
        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f.ws().remove_staged(&plan, staged).is_ok()
        }));
        assert!(killed.is_err(), "{rel}: the removal ran past its kill");
        let entry = f.trash().join(&id);
        assert!(entry.join("payload").exists(), "{rel}");
        assert!(!entry.join("meta.json").exists(), "{rel}");

        let f = f.reopen();
        assert!(intents(&f.trash()).is_empty(), "{rel}");
        let listed = f.listed(&id);
        assert_eq!(
            (listed.is_dir, listed.size, listed.original_path.as_str()),
            (is_dir, size, rel)
        );
    }
}

/// A file modified in the past but inside the stamp window of its check
/// cannot be shown unchanged by its marks: it is drifted, and stays through
/// the round while its neighbour goes. A run too slow to check the file
/// inside its window proves nothing and is made again.
#[test]
fn a_file_modified_within_the_stamp_window_is_not_verified_by_its_marks() {
    for attempt in 0..5 {
        let f = Fixture::forced();
        f.write("dir/notes/a.md", "alpha");
        f.write("dir/notes/b.md", "bravo");
        let started = Instant::now();
        set_modified(
            &f.abs("dir/notes/b.md"),
            SystemTime::now() - Duration::from_millis(10),
        );
        let (mut issued, id) = f.publish("dir/notes");
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        if started.elapsed() >= Duration::from_millis(1_900) {
            eprintln!("attempt {attempt}: the check came after the stamp window, again");
            continue;
        }
        assert_eq!(
            (check.verified, check.drifted, check.uncertain),
            (2, 1, 0),
            "{check:?}"
        );
        f.remove_all(&mut issued, usize::MAX);
        let hidden = f.tombstone("dir", &id);
        assert_eq!(std::fs::read(hidden.join("b.md")).unwrap(), b"bravo");
        assert!(!hidden.join("a.md").exists());
        return;
    }
    panic!("no run checked the file inside its stamp window");
}

/// A batch counts namespace operations: a file costs two, its move aside
/// and its unlink, and a folder one. A call tries one entry whatever its
/// batch, and stops before an entry the rest of the batch does not cover.
#[test]
fn a_batch_counts_the_move_aside_and_the_unlink_of_each_file() {
    let f = Fixture::forced();
    for name in ["a.md", "b.md", "c.md"] {
        f.write(&format!("dir/notes/{name}"), "bytes");
    }
    let (mut issued, _id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 4, "{check:?}");
    let batches = [(0, 1, 3), (2, 1, 2), (3, 2, 0)];
    for (batch, removed, remaining) in batches {
        assert_eq!(
            f.ws().remove_verified(&mut issued, batch).unwrap(),
            RemovalProgress { removed, remaining },
            "a batch of {batch}"
        );
    }
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
}

/// A copy again cancelled before its first byte answers `Cancelled` and
/// spends nothing: the copy is as it was, the file is still drifted, and
/// the next call copies it and verifies it.
#[test]
fn a_cancelled_copy_again_leaves_the_file_drifted_for_the_next_call() {
    let f = Fixture::forced();
    f.write("dir/a", "a");
    let (mut issued, id) = f.publish("dir");
    let a = f.tombstone("", &id).join("a");
    let copy = f.trash().join(&id).join("payload/a");
    std::fs::write(&a, "longer").unwrap();
    backdate(&a);
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.drifted, 1, "{check:?}");

    let cancel = Arc::new(AtomicBool::new(false));
    let _hook = removal_hooks::at(&f.abs("dir"), Step::Recopying, {
        let cancel = Arc::clone(&cancel);
        move || cancel.store(true, Ordering::SeqCst)
    });
    let cancelled = f
        .ws()
        .recopy_drifted(&mut issued, &|| cancel.load(Ordering::SeqCst));
    assert!(
        matches!(cancelled, Err(ChanError::Cancelled)),
        "{cancelled:?}"
    );
    assert_eq!(std::fs::read(&copy).unwrap(), b"a");

    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!(
        (check.verified, check.drifted, check.uncertain),
        (2, 0, 0),
        "{check:?}"
    );
    assert_eq!(std::fs::read(&copy).unwrap(), b"longer");
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
}
