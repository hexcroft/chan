use super::*;
use crate::library::Library;
use removal_hooks::Step;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// A workspace with its startup recovery stopped, so nothing but the test
/// touches its tree, its trash or its stores.
struct Fixture {
    workspace: Arc<Workspace>,
    library: Library,
    root: TempDir,
    _config: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let config = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        Self {
            workspace,
            library,
            root,
            _config: config,
        }
    }

    /// The same workspace closed and opened again, which runs the replay.
    fn reopen(self) -> Self {
        let Self {
            workspace,
            library,
            root,
            _config,
        } = self;
        drop(workspace);
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        Self {
            workspace,
            library,
            root,
            _config,
        }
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

    fn write(&self, rel: &str, bytes: &str) {
        let path = self.abs(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// [`seed_folder`] at `rel`.
    fn seed_folder(&self, rel: &str) -> BTreeMap<String, Vec<u8>> {
        seed_folder(&self.abs(rel))
    }

    fn reserve_and_plan(&self, rel: &str) -> (RemovalReservation, RemovalPlan) {
        let mut reservation = self.ws().reserve_removal(rel).unwrap();
        let plan = self.ws().plan_removal(&mut reservation, &|| false).unwrap();
        (reservation, plan)
    }
}

/// A folder at `dir` holding nested files, a `.git` with a file in it and an
/// empty folder: seven entries, 14 bytes. Answers what is below it.
fn seed_folder(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    for (rel, bytes) in [
        ("a.md", "alpha"),
        ("sub/b.md", "bravo!"),
        (".git/HEAD", "ref"),
    ] {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    std::fs::create_dir_all(dir.join("empty")).unwrap();
    files_below(dir)
}

/// Every file under `dir` with its bytes, and every folder as an entry with
/// no bytes, keyed by its path below `dir`.
fn files_below(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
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

/// The names under the trash's hidden prefix in `dir`, read with
/// `std::fs::read_dir`, which hides nothing.
fn hidden_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(trash::TOMBSTONE_PREFIX))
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

/// The entries of `trash` that still hold a delete intent.
fn intents(trash: &Path) -> Vec<PathBuf> {
    entry_dirs(trash)
        .into_iter()
        .filter(|entry| entry.join(trash::INTENT_FILE).exists())
        .collect()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Whether this process ignores permission bits, as root does.
#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn reserving_a_missing_or_special_leaf_makes_no_trash_entry() {
    let f = Fixture::new();
    match f.ws().reserve_removal("dir/gone.md") {
        Err(ChanError::NotFound(message)) => assert_eq!(message, "not found: dir/gone.md"),
        other => panic!("{other:?}"),
    }
    assert!(entry_dirs(&f.trash()).is_empty());

    #[cfg(unix)]
    {
        f.write("target.md", "t");
        std::os::unix::fs::symlink("target.md", f.abs("link.md")).unwrap();
        let fifo = std::ffi::CString::new(f.abs("pipe").as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: fifo is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        for special in ["link.md", "pipe"] {
            assert!(
                matches!(
                    f.ws().reserve_removal(special),
                    Err(ChanError::SpecialFile { .. })
                ),
                "{special}"
            );
        }
        assert!(entry_dirs(&f.trash()).is_empty());
    }
}

#[test]
fn a_reservation_writes_its_intent_and_marker_and_no_sweep_takes_it() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let reservation = f.ws().reserve_removal("dir/notes/").unwrap();
    let id = reservation.id().to_string();
    let entry = f.trash().join(&id);
    assert_eq!(reservation.mode(), RemovalMode::SameDevice);
    assert_eq!(reservation.source_path(), "dir/notes");
    assert_eq!(
        reservation.tombstone_path(),
        format!("dir/.chan-trash-del-{id}")
    );

    let intent: serde_json::Value =
        serde_json::from_slice(&std::fs::read(entry.join("delete-intent.json")).unwrap()).unwrap();
    let keys: Vec<&String> = intent.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "created_at",
            "mode",
            "source_path",
            "tombstone",
            "trash_id",
            "version"
        ]
    );
    assert_eq!(intent["version"], 1);
    assert_eq!(intent["source_path"], "dir/notes");
    assert_eq!(intent["tombstone"], format!(".chan-trash-del-{id}"));
    assert_eq!(intent["trash_id"], id.as_str());
    assert_eq!(intent["mode"], "same_device");
    assert!(intent["created_at"].as_i64().unwrap() > 0);
    assert!(entry.join("recover-me.txt").is_file());
    assert!(
        hidden_names(&f.abs("dir")).is_empty(),
        "nothing in the tree"
    );

    trash::sweep_expired(&f.trash(), 0).unwrap();
    assert!(entry.is_dir(), "a sweep took the reserved entry");

    let top = f.ws().reserve_removal("dir").unwrap();
    assert_eq!(
        top.tombstone_path(),
        format!(".chan-trash-del-{}", top.id())
    );
    f.ws().discard_removal(top).unwrap();
    f.ws().discard_removal(reservation).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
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

#[test]
fn a_reservation_sweeps_expired_entries_and_planning_and_removing_do_not() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let first = plant_expired(&f.trash(), "0000000000000000001");
    let mut reservation = f.ws().reserve_removal("a.md").unwrap();
    assert!(!first.exists(), "the reservation did not sweep");

    let second = plant_expired(&f.trash(), "0000000000000000002");
    let plan = f.ws().plan_removal(&mut reservation, &|| false).unwrap();
    f.ws().remove_planned(&plan, reservation).unwrap();
    assert!(
        second.join("meta.json").exists(),
        "planning or removing swept"
    );
}

#[test]
fn a_plan_counts_a_folder_and_a_file_and_stops_when_cancelled() {
    let f = Fixture::new();
    f.seed_folder("notes");
    let (folder, plan) = f.reserve_and_plan("notes");
    assert!(plan.is_folder());
    assert_eq!(plan.path(), "notes");
    assert_eq!(plan.size(), 14);
    assert_eq!(plan.entry_count(), 7);
    assert_eq!(plan.unread(), 0);
    f.ws().discard_removal(folder).unwrap();

    let (file, plan) = f.reserve_and_plan("notes/sub/b.md");
    assert!(!plan.is_folder());
    assert_eq!((plan.size(), plan.entry_count(), plan.unread()), (6, 1, 0));
    f.ws().discard_removal(file).unwrap();

    let mut reservation = f.ws().reserve_removal("notes").unwrap();
    assert!(matches!(
        f.ws().plan_removal(&mut reservation, &|| true),
        Err(ChanError::Cancelled)
    ));
    f.ws().discard_removal(reservation).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
}

#[test]
fn a_same_device_probe_proves_the_mode_and_leaves_nothing() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (reservation, _plan) = f.reserve_and_plan("dir/notes");
    assert_eq!(reservation.mode(), RemovalMode::SameDevice);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    let entry = f.trash().join(reservation.id());
    assert!(!entry.join("probe").exists());
    let intent = trash::read_intent(&entry).unwrap().unwrap();
    assert_eq!(intent.mode, trash::IntentMode::SameDevice);
    f.ws().discard_removal(reservation).unwrap();
}

#[test]
fn a_probe_refused_as_crossing_devices_turns_the_mode_before_answering() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let _cross = removal_hooks::fail_probe(f.ws(), std::io::ErrorKind::CrossesDevices);
    let mut reservation = f.ws().reserve_removal("dir/notes").unwrap();
    let entry = f.trash().join(reservation.id());
    let seen = Arc::new(Mutex::new(None));
    let _probed = removal_hooks::at(&f.abs("dir/notes"), Step::Probed, {
        let entry = entry.clone();
        let seen = Arc::clone(&seen);
        move || *seen.lock().unwrap() = Some(trash::read_intent(&entry).unwrap().unwrap().mode)
    });
    let plan = f.ws().plan_removal(&mut reservation, &|| false).unwrap();
    assert_eq!(reservation.mode(), RemovalMode::CrossDevice);
    assert_eq!(
        *seen.lock().unwrap(),
        Some(trash::IntentMode::SameDevice),
        "the hook runs before the probe's answer is acted on"
    );
    let intent: serde_json::Value =
        serde_json::from_slice(&std::fs::read(entry.join("delete-intent.json")).unwrap()).unwrap();
    assert_eq!(intent["mode"], "cross_device");
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(!entry.join("probe").exists());

    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    assert!(matches!(failure.error, ChanError::Io(_)), "{failure:?}");
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert!(entry_dirs(&f.trash()).is_empty());
    assert!(f.abs("dir/notes/a.md").is_file());
}

#[test]
fn another_probe_refusal_is_the_answer_and_leaves_nothing() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let _denied = removal_hooks::fail_probe(f.ws(), std::io::ErrorKind::PermissionDenied);
    let mut reservation = f.ws().reserve_removal("dir/notes").unwrap();
    let entry = f.trash().join(reservation.id());
    assert!(f.ws().plan_removal(&mut reservation, &|| false).is_err());
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(!entry.join("probe").exists());
    f.ws().discard_removal(reservation).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_read_only_folder_refuses_the_probe_with_nothing_left() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let mut reservation = f.ws().reserve_removal("dir/notes").unwrap();
    set_mode(&f.abs("dir"), 0o555);
    let planned = f.ws().plan_removal(&mut reservation, &|| false);
    set_mode(&f.abs("dir"), 0o755);
    assert!(planned.is_err());
    assert!(hidden_names(&f.abs("dir")).is_empty());
    f.ws().discard_removal(reservation).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
}

#[test]
fn a_forced_cross_device_reservation_runs_no_probe() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let _forced = removal_hooks::force_cross_device(f.ws());
    let probed = Arc::new(AtomicBool::new(false));
    let _probed = removal_hooks::at(&f.abs("dir/notes"), Step::Probed, {
        let probed = Arc::clone(&probed);
        move || probed.store(true, Ordering::SeqCst)
    });
    let mut reservation = f.ws().reserve_removal("dir/notes").unwrap();
    assert_eq!(reservation.mode(), RemovalMode::CrossDevice);
    f.ws().plan_removal(&mut reservation, &|| false).unwrap();
    assert_eq!(reservation.mode(), RemovalMode::CrossDevice);
    assert!(!probed.load(Ordering::SeqCst), "a probe ran");
    let intent = trash::read_intent(&f.trash().join(reservation.id()))
        .unwrap()
        .unwrap();
    assert_eq!(intent.mode, trash::IntentMode::CrossDevice);
    f.ws().discard_removal(reservation).unwrap();
}

#[test]
fn a_planned_folder_goes_whole_into_the_trash_and_restores() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    let issued = f.ws().remove_planned(&plan, reservation).unwrap();
    assert!(issued.is_complete());
    assert!(issued.is_folder());
    assert_eq!(issued.mode(), RemovalMode::SameDevice);
    assert_eq!(issued.path(), "dir/notes");
    assert_eq!(issued.trash_id(), id);

    assert!(!f.abs("dir/notes").exists());
    assert!(hidden_names(&f.abs("dir")).is_empty());
    let entry = f.trash().join(&id);
    assert!(!entry.join("delete-intent.json").exists());
    assert!(!entry.join("recover-me.txt").exists());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].original_path, "dir/notes");
    assert!(listed[0].is_dir);
    assert_eq!(listed[0].size, 14);

    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

#[test]
fn a_planned_file_goes_in_one_rename_with_its_bytes_as_they_are() {
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    let id = reservation.id().to_string();
    let tombstoned = Arc::new(AtomicBool::new(false));
    let _hook = removal_hooks::at(&f.abs("dir/a.md"), Step::Tombstoned, {
        let tombstoned = Arc::clone(&tombstoned);
        move || tombstoned.store(true, Ordering::SeqCst)
    });
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(f.abs("dir/a.md"))
            .unwrap();
        file.write_all(b" more").unwrap();
    }
    let issued = f.ws().remove_planned(&plan, reservation).unwrap();
    assert!(issued.is_complete());
    assert!(!issued.is_folder());
    assert!(
        !tombstoned.load(Ordering::SeqCst),
        "a file took a hidden name"
    );
    assert!(!f.abs("dir/a.md").exists());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].size, 10);
    assert!(!listed[0].is_dir);
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha more");
}

/// Assert `failure` is the write conflict with nothing moved, and no entry
/// is left in the trash.
fn assert_drift(f: &Fixture, failure: RemovalFailure) {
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
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// Hooks that note whether a removal of `rel` renamed anything: a folder to
/// its hidden name, or a source into its trash entry.
fn note_renames(f: &Fixture, rel: &str) -> (Arc<AtomicBool>, [removal_hooks::HookGuard; 2]) {
    let renamed = Arc::new(AtomicBool::new(false));
    let guards = [Step::Tombstoned, Step::PayloadPlaced].map(|step| {
        let renamed = Arc::clone(&renamed);
        removal_hooks::at(&f.abs(rel), step, move || {
            renamed.store(true, Ordering::SeqCst)
        })
    });
    (renamed, guards)
}

#[test]
fn drift_since_the_plan_is_a_write_conflict_with_nothing_moved() {
    let f = Fixture::new();

    // The folder that holds the source is another one, the source itself
    // moved into it: only the folder's identity tells.
    let before = f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    std::fs::rename(f.abs("dir"), f.abs("dir-old")).unwrap();
    std::fs::create_dir(f.abs("dir")).unwrap();
    std::fs::rename(f.abs("dir-old/notes"), f.abs("dir/notes")).unwrap();
    let (renamed, _hooks) = note_renames(&f, plan.path());
    assert_drift(&f, f.ws().remove_planned(&plan, reservation).unwrap_err());
    assert!(
        !renamed.load(Ordering::SeqCst),
        "{} was renamed",
        plan.path()
    );
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());

    let before = f.seed_folder("tree");
    let (reservation, plan) = f.reserve_and_plan("tree");
    std::fs::rename(f.abs("tree"), f.abs("tree-old")).unwrap();
    std::fs::create_dir(f.abs("tree")).unwrap();
    let (renamed, _hooks) = note_renames(&f, plan.path());
    assert_drift(&f, f.ws().remove_planned(&plan, reservation).unwrap_err());
    assert!(
        !renamed.load(Ordering::SeqCst),
        "{} was renamed",
        plan.path()
    );
    assert_eq!(files_below(&f.abs("tree-old")), before);
    assert!(f.abs("tree").is_dir());

    f.write("a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("a.md");
    // Keep the original inode allocated so the replacement cannot reuse it.
    std::fs::rename(f.abs("a.md"), f.abs("a-old.md")).unwrap();
    f.write("a.md", "another");
    let (renamed, _hooks) = note_renames(&f, plan.path());
    assert_drift(&f, f.ws().remove_planned(&plan, reservation).unwrap_err());
    assert!(
        !renamed.load(Ordering::SeqCst),
        "{} was renamed",
        plan.path()
    );
    assert_eq!(std::fs::read(f.abs("a.md")).unwrap(), b"another");
    assert_eq!(std::fs::read(f.abs("a-old.md")).unwrap(), b"alpha");
    assert!(hidden_names(f.workspace.root()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_root_renamed_away_is_its_loss_with_nothing_moved() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("a.md");
    let moved = f.root.path().with_extension("moved");
    std::fs::rename(f.root.path(), &moved).unwrap();
    let (renamed, _hooks) = note_renames(&f, "a.md");
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    std::fs::rename(&moved, f.root.path()).unwrap();
    assert!(!renamed.load(Ordering::SeqCst), "a.md was renamed");
    assert!(
        matches!(failure.error, ChanError::WorkspaceRootMissing(_)),
        "{failure:?}"
    );
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(std::fs::read(f.abs("a.md")).unwrap(), b"alpha");
}

/// On Windows the root cannot be renamed away while its workspace is open:
/// the workspace holds handles on it and inside it, and NTFS refuses to
/// rename a folder while a handle inside it is open. The rename is refused,
/// and the planned removal then moves the file whole into its trash entry,
/// from which it restores with its bytes.
#[cfg(windows)]
#[test]
fn a_root_renamed_away_is_its_loss_with_nothing_moved() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("a.md");
    let id = reservation.id().to_string();
    let moved = f.root.path().with_extension("moved");
    let rename = std::fs::rename(f.root.path(), &moved);
    assert!(
        matches!(
            &rename,
            Err(refused) if refused.raw_os_error() == Some(32)
                || refused.kind() == std::io::ErrorKind::PermissionDenied
        ),
        "the rename of the root: {rename:?}"
    );
    let (renamed, _hooks) = note_renames(&f, "a.md");
    let issued = f
        .ws()
        .remove_planned(&plan, reservation)
        .unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(renamed.load(Ordering::SeqCst), "a.md was not moved");
    assert!(issued.is_complete());
    assert!(!issued.is_folder());
    assert!(!moved.exists());
    assert!(!f.abs("a.md").exists());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|entry| (entry.size, entry.is_dir))
            .collect::<Vec<_>>(),
        [(5, false)]
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("a.md")).unwrap(), b"alpha");
}

#[test]
fn a_folder_put_at_a_planned_file_after_the_checks_goes_back_whole() {
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    let _swap = removal_hooks::at(&f.abs("dir/a.md"), Step::Checked, {
        let path = f.abs("dir/a.md");
        move || {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("inner.txt"), "theirs").unwrap();
        }
    });
    assert_drift(&f, f.ws().remove_planned(&plan, reservation).unwrap_err());
    assert_eq!(
        std::fs::read(f.abs("dir/a.md/inner.txt")).unwrap(),
        b"theirs"
    );
    assert!(hidden_names(&f.abs("dir")).is_empty());
}

#[test]
fn another_folder_put_at_a_planned_folder_after_the_checks_goes_back() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let _swap = removal_hooks::at(&f.abs("dir/notes"), Step::Checked, {
        let (path, old) = (f.abs("dir/notes"), f.abs("dir/notes-old"));
        move || {
            std::fs::rename(&path, &old).unwrap();
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("theirs.md"), "theirs").unwrap();
        }
    });
    assert_drift(&f, f.ws().remove_planned(&plan, reservation).unwrap_err());
    assert_eq!(
        std::fs::read(f.abs("dir/notes/theirs.md")).unwrap(),
        b"theirs"
    );
    assert_eq!(files_below(&f.abs("dir/notes-old")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
}

#[cfg(unix)]
#[test]
fn a_refused_placement_puts_the_folder_back_or_beside_or_keeps_it_for_the_replay() {
    if is_root() {
        return;
    }
    // The entry is read-only from the tombstone on: the folder cannot go in.
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let entry = f.trash().join(reservation.id());
    let _hook = removal_hooks::at(&f.abs("dir/notes"), Step::Tombstoned, {
        let entry = entry.clone();
        move || set_mode(&entry, 0o555)
    });
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    set_mode(&entry, 0o755);
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());

    // Another folder took the name meanwhile: the source goes beside it.
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let entry = f.trash().join(reservation.id());
    let _hook = removal_hooks::at(&f.abs("dir/notes"), Step::Tombstoned, {
        let entry = entry.clone();
        let taken = f.abs("dir/notes");
        move || {
            set_mode(&entry, 0o555);
            std::fs::create_dir(&taken).unwrap();
        }
    });
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    set_mode(&entry, 0o755);
    assert_eq!(
        failure.content,
        RemovalContent::MovedTo("dir/notes copy".into())
    );
    assert_eq!(files_below(&f.abs("dir/notes copy")), before);
    assert!(files_below(&f.abs("dir/notes")).is_empty());
    std::fs::remove_dir(f.abs("dir/notes")).unwrap();
    std::fs::rename(f.abs("dir/notes copy"), f.abs("dir/notes")).unwrap();

    // The folder that holds it is read-only too: nothing can move it.
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let entry = f.trash().join(reservation.id());
    let _hook = removal_hooks::at(&f.abs("dir/notes"), Step::Tombstoned, {
        let entry = entry.clone();
        let parent = f.abs("dir");
        move || {
            set_mode(&entry, 0o555);
            set_mode(&parent, 0o555);
        }
    });
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    set_mode(&entry, 0o755);
    set_mode(&f.abs("dir"), 0o755);
    assert_eq!(failure.content, RemovalContent::AtTombstone);
    assert!(entry.join("delete-intent.json").is_file());
    assert!(entry.join("recover-me.txt").is_file());
    assert_eq!(hidden_names(&f.abs("dir")).len(), 1);

    let f = f.reopen();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    assert!(entry_dirs(&f.trash()).is_empty());
}

#[test]
fn a_refused_meta_puts_the_folder_back_or_keeps_it_for_the_replay() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());

    // The hidden name is taken when the payload would come back by it.
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    let entry = f.trash().join(&id);
    let tombstone = f.abs(reservation.tombstone_path());
    trash::inject_test_meta_write_failure(&f.trash(), Some(&tombstone));
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    assert_eq!(failure.content, RemovalContent::InTrashForReplay);
    assert!(entry.join("delete-intent.json").is_file());
    assert!(entry.join("recover-me.txt").is_file());
    assert!(entry.join("payload").is_dir());
    std::fs::remove_dir_all(&tombstone).unwrap();

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].original_path, "dir/notes");
    assert!(listed[0].is_dir);
    assert_eq!(listed[0].size, 14);
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

#[cfg(unix)]
#[test]
fn an_unlink_refused_after_the_meta_still_answers_the_removal() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    let entry = f.trash().join(&id);
    let _hook = removal_hooks::at(&f.abs("dir/notes"), Step::MetaPublished, {
        let entry = entry.clone();
        move || set_mode(&entry, 0o555)
    });
    let issued = f.ws().remove_planned(&plan, reservation).unwrap();
    set_mode(&entry, 0o755);
    assert!(issued.is_complete());
    assert!(entry.join("delete-intent.json").is_file());

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    assert!(!entry.join("recover-me.txt").exists());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
}

#[test]
fn removing_walks_no_tree_of_the_workspace_or_its_trash() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    f.write("dir/a.md", "alpha");
    for rel in ["dir/notes", "dir/a.md"] {
        let (reservation, plan) = f.reserve_and_plan(rel);
        let walks = listing_limit_test_hooks::walks_built(f.ws());
        let trash_walks =
            trash::tree_walks::under(&f.trash()) + trash::tree_walks::under(f.workspace.root());
        f.ws().remove_planned(&plan, reservation).unwrap();
        assert_eq!(
            listing_limit_test_hooks::walks_built(f.ws()),
            walks,
            "{rel}"
        );
        assert_eq!(
            trash::tree_walks::under(&f.trash()) + trash::tree_walks::under(f.workspace.root()),
            trash_walks,
            "{rel}"
        );
        assert_eq!(trash_walks, 0, "{rel}");
    }
    assert_eq!(
        listing_limit_test_hooks::walks_built(f.ws()).get("dir/notes"),
        Some(&1),
        "the plan's walk is counted"
    );
}

#[test]
fn a_discard_after_a_probe_or_a_forced_mode_leaves_nothing() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let listed = |f: &Fixture| {
        let mut names: Vec<String> = std::fs::read_dir(f.abs("dir"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };

    let (reservation, _plan) = f.reserve_and_plan("dir/notes");
    f.ws().discard_removal(reservation).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(listed(&f), ["notes"]);

    // A probe the process left behind under the hidden name.
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    std::fs::create_dir(f.abs(reservation.tombstone_path())).unwrap();
    f.ws().discard_removal(reservation).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(listed(&f), ["notes"]);

    let forced = removal_hooks::force_cross_device(f.ws());
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    drop(forced);
    f.ws().discard_removal(reservation).unwrap();
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(listed(&f), ["notes"]);
}

#[cfg(unix)]
const KILL_CONFIG: &str = "CHAN_TEST_REMOVAL_KILL_CONFIG";
#[cfg(unix)]
const KILL_ROOT: &str = "CHAN_TEST_REMOVAL_KILL_ROOT";

/// Run the test `name` again in a child process, which removes `dir/notes`
/// and aborts at `step`; then reopen the workspace in this process and
/// answer it with the folder's content from before. In the child, the
/// removal itself, which never returns.
#[cfg(unix)]
fn killed_at(name: &str, step: Step) -> (Fixture, BTreeMap<String, Vec<u8>>) {
    use std::os::unix::process::ExitStatusExt as _;

    if let Some(config) = std::env::var_os(KILL_CONFIG) {
        let root = PathBuf::from(std::env::var_os(KILL_ROOT).unwrap());
        let library = Library::open_at(PathBuf::from(config)).unwrap();
        let workspace = library.open_workspace(&root).unwrap();
        workspace.stop_open_recovery();
        let _kill = removal_hooks::at(&workspace.root().join("dir/notes"), step, || {
            std::process::abort()
        });
        let mut reservation = workspace.reserve_removal("dir/notes").unwrap();
        let plan = workspace.plan_removal(&mut reservation, &|| false).unwrap();
        let _ = workspace.remove_planned(&plan, reservation);
        panic!("the removal ran past its kill at {step:?}");
    }

    let config = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let config_path = config.path().join("config.toml");
    Library::open_at(config_path.clone())
        .unwrap()
        .register_workspace(root.path())
        .unwrap();
    let before = seed_folder(&root.path().join("dir/notes"));
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(KILL_CONFIG, &config_path)
        .env(KILL_ROOT, root.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGABRT),
        "the child did not die by abort ({:?}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let library = Library::open_at(config_path).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    workspace.stop_open_recovery();
    (
        Fixture {
            workspace,
            library,
            root,
            _config: config,
        },
        before,
    )
}

/// After a kill and a reopen the folder is at its name with its content or
/// is exactly one restorable trash entry, never neither and never both;
/// nothing is left under the hidden name and no entry holds an intent.
/// Answers whether the folder is at its name.
#[cfg(unix)]
fn assert_one_place(f: &Fixture, before: &BTreeMap<String, Vec<u8>>) -> bool {
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    let at_name = f.abs("dir/notes").exists();
    if at_name {
        assert_eq!(&files_below(&f.abs("dir/notes")), before);
    }
    let entries: Vec<_> = f
        .ws()
        .trash_list()
        .unwrap()
        .into_iter()
        .filter(|entry| entry.original_path == "dir/notes")
        .collect();
    assert_eq!(
        at_name,
        entries.is_empty(),
        "at its name: {at_name}, entries: {entries:?}"
    );
    if let [entry] = entries.as_slice() {
        f.ws().trash_restore(&entry.id).unwrap();
        assert_eq!(&files_below(&f.abs("dir/notes")), before);
    } else {
        assert!(entries.is_empty(), "{entries:?}");
    }
    at_name
}

#[cfg(unix)]
#[test]
fn a_kill_at_the_hidden_name_reopens_to_the_folder_at_its_name() {
    let (f, before) = killed_at(
        "workspace::removal_tests::a_kill_at_the_hidden_name_reopens_to_the_folder_at_its_name",
        Step::Tombstoned,
    );
    assert!(assert_one_place(&f, &before));
}

#[cfg(unix)]
#[test]
fn a_kill_with_the_payload_placed_reopens_to_one_restorable_entry() {
    let (f, before) = killed_at(
        "workspace::removal_tests::a_kill_with_the_payload_placed_reopens_to_one_restorable_entry",
        Step::PayloadPlaced,
    );
    assert!(!assert_one_place(&f, &before));
}

#[cfg(unix)]
#[test]
fn a_kill_after_the_probe_reopens_to_the_folder_and_no_entry() {
    let (f, before) = killed_at(
        "workspace::removal_tests::a_kill_after_the_probe_reopens_to_the_folder_and_no_entry",
        Step::Probed,
    );
    assert!(assert_one_place(&f, &before));
    assert!(entry_dirs(&f.trash()).is_empty());
}

#[test]
fn the_replay_removes_a_probe_left_beside_the_source() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    std::fs::create_dir(f.abs(reservation.tombstone_path())).unwrap();
    drop(reservation);

    let f = f.reopen();
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    let names: Vec<_> = std::fs::read_dir(f.abs("dir"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["notes"], "the probe was given a visible name");
    assert!(entry_dirs(&f.trash()).is_empty());
}

#[test]
fn the_replay_gives_a_source_under_the_hidden_name_the_first_free_name() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    std::fs::rename(f.abs("dir/notes"), f.abs(reservation.tombstone_path())).unwrap();
    f.write("dir/notes/new.md", "new");
    drop(reservation);

    let f = f.reopen();
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert_eq!(files_below(&f.abs("dir/notes copy")), before);
    assert_eq!(std::fs::read(f.abs("dir/notes/new.md")).unwrap(), b"new");
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// A cross-device delete interrupted with its copy in the entry and its
/// original still under the hidden name reopens to an ordinary entry and the
/// original under the first free name beside the source's, never the
/// source's own; a staging folder with no delete in flight is removed and
/// one with a delete in flight kept.
#[test]
fn the_replay_of_a_cross_device_delete_leaves_nothing_hidden() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let forced = removal_hooks::force_cross_device(f.ws());
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    drop(forced);
    let id = reservation.id().to_string();
    let entry = f.trash().join(&id);
    std::fs::rename(f.abs("dir/notes"), f.abs(reservation.tombstone_path())).unwrap();
    std::fs::create_dir(entry.join("payload")).unwrap();
    std::fs::write(entry.join("payload/a.md"), "alpha").unwrap();
    let staging = trash::staging_root(&f.workspace.paths().root);
    std::fs::create_dir_all(staging.join(&id)).unwrap();
    std::fs::create_dir_all(staging.join("orphan")).unwrap();
    let held = f.trash().join("held");
    std::fs::create_dir_all(&held).unwrap();
    trash::write_intent(
        &held,
        &trash::DeleteIntent::new("held", "../escape", trash::IntentMode::SameDevice),
    )
    .unwrap();
    std::fs::create_dir_all(staging.join("held")).unwrap();
    drop(reservation);

    let f = f.reopen();
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert_eq!(files_below(&f.abs("dir/notes copy")), before);
    assert!(!f.abs("dir/notes").exists());
    assert!(!entry.join("delete-intent.json").exists());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].size, 5);
    assert!(!staging.join(&id).exists());
    assert!(!staging.join("orphan").exists());
    assert!(
        staging.join("held").is_dir(),
        "a delete in flight lost its staging"
    );
    assert!(
        held.join("delete-intent.json").is_file(),
        "an intent naming no workspace path was acted on"
    );
}

#[test]
fn the_marker_stays_from_the_reservation_until_the_meta_lands() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let entry = f.trash().join(reservation.id());
    let seen = Arc::new(Mutex::new(None));
    let _hook = removal_hooks::at(&f.abs("dir/notes"), Step::PayloadPlaced, {
        let entry = entry.clone();
        let seen = Arc::clone(&seen);
        move || {
            *seen.lock().unwrap() = Some((
                entry.join("recover-me.txt").is_file(),
                entry.join("meta.json").exists(),
            ))
        }
    });
    f.ws().remove_planned(&plan, reservation).unwrap();
    assert_eq!(*seen.lock().unwrap(), Some((true, false)));
    assert!(!entry.join("recover-me.txt").exists());
}

/// A workspace with notes under `notes/` and one beside it, indexed.
fn indexed_fixture() -> Fixture {
    let f = Fixture::new();
    f.write("notes/a.md", "# A\nalpha [[kept]]\n");
    f.write("notes/sub/b.md", "# B\nbravo\n");
    f.write("kept.md", "# Kept\n[[notes/a]]\n");
    f.ws().reindex(None).unwrap();
    assert_eq!(
        f.ws().indexed_paths().unwrap(),
        ["kept.md", "notes/a.md", "notes/sub/b.md"]
    );
    f
}

fn remove_now(f: &Fixture, rel: &str) {
    let (reservation, plan) = f.reserve_and_plan(rel);
    f.ws().remove_planned(&plan, reservation).unwrap();
}

#[test]
fn forgetting_a_removed_folder_drops_its_rows_from_both_stores() {
    let f = indexed_fixture();
    remove_now(&f, "notes");
    let forgot = f
        .ws()
        .forget_removed("notes", Instant::now() + Duration::from_secs(1));
    assert_eq!(
        forgot,
        ForgetRemoved {
            graph: Forgot::Done,
            index: Forgot::Done
        }
    );
    assert_eq!(f.ws().graph().unwrap().files().unwrap(), ["kept.md"]);
    assert_eq!(f.ws().indexed_paths().unwrap(), ["kept.md"]);
}

/// The writers are held by the hook's helper thread, here from the test's
/// own thread, which then forgets: the forget gives up at its deadline well
/// before the hold (30 s at most, dropped once the forget answers) ends.
#[test]
fn forgetting_gives_up_at_its_deadline_while_the_writers_are_held() {
    let f = indexed_fixture();
    remove_now(&f, "notes");
    let hold = removal_hooks::hold_index_locks(&f.workspace);
    let start = Instant::now();
    let forgot = f
        .ws()
        .forget_removed("notes", start + Duration::from_secs(1));
    let waited = start.elapsed();
    drop(hold);
    assert_eq!(
        forgot,
        ForgetRemoved {
            graph: Forgot::Busy,
            index: Forgot::Busy
        }
    );
    assert!(
        waited >= Duration::from_secs(1) && waited < Duration::from_secs(5),
        "gave up after {waited:?}"
    );
    assert_eq!(
        f.ws().graph().unwrap().files().unwrap(),
        ["kept.md", "notes/a.md", "notes/sub/b.md"]
    );
    assert_eq!(
        f.ws().indexed_paths().unwrap(),
        ["kept.md", "notes/a.md", "notes/sub/b.md"]
    );
}

#[test]
fn forgetting_opens_no_store() {
    let config = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    let entry = library.register_workspace(root.path()).unwrap();
    let (mut workspace, _plan) = Workspace::open(
        entry,
        library.walk_filter(),
        library.transfer_max_bytes(),
        config.path(),
        crate::index::IndexOpenOptions::default(),
    )
    .unwrap();
    let unopened = Arc::get_mut(&mut workspace).unwrap();
    drop(unopened.graph.take());
    drop(unopened.index.take());
    let forgot = workspace.forget_removed("notes", Instant::now() + Duration::from_secs(1));
    assert_eq!(
        forgot,
        ForgetRemoved {
            graph: Forgot::Unopened,
            index: Forgot::Unopened
        }
    );
    assert!(workspace.graph.get().is_none());
    assert!(workspace.index.get().is_none());
}

#[test]
fn the_removal_types_are_send_and_static() {
    fn assert_send_static<T: Send + 'static>() {}
    assert_send_static::<RemovalReservation>();
    assert_send_static::<RemovalPlan>();
    assert_send_static::<RemovalIssued>();
    assert_send_static::<RemovalFailure>();
    assert_send_static::<StagedRemoval>();
    assert_send_static::<removal_hooks::IndexLockHold>();
}

#[test]
fn a_removal_failure_reads_and_converts_as_its_error() {
    let failure = RemovalFailure {
        error: ChanError::NotFound("not found: a.md".into()),
        content: RemovalContent::MovedTo("a copy.md".into()),
    };
    assert_eq!(
        failure.to_string(),
        ChanError::NotFound("not found: a.md".into()).to_string()
    );
    let source = std::error::Error::source(&failure).unwrap();
    assert_eq!(source.to_string(), failure.error.to_string());
    match ChanError::from(failure) {
        ChanError::NotFound(message) => assert_eq!(message, "not found: a.md"),
        other => panic!("{other:?}"),
    }
}

/// A delete whose source is in its entry, with no meta.json, reopens to one
/// restorable entry even when the source's folder is gone by then: nothing
/// of that folder is needed to finish it. A cross-device delete in the same
/// state finishes too, its copy restorable, while its original stays under
/// the hidden name in the folder that moved.
#[test]
fn a_placed_payload_whose_folder_is_gone_reopens_to_one_restorable_entry() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (reservation, _plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    std::fs::rename(f.abs("dir/notes"), f.trash().join(&id).join("payload")).unwrap();
    drop(reservation);

    f.seed_folder("other/notes");
    let forced = removal_hooks::force_cross_device(f.ws());
    let crossing = f.ws().reserve_removal("other/notes").unwrap();
    drop(forced);
    let crossing_entry = f.trash().join(crossing.id());
    std::fs::rename(f.abs("other/notes"), f.abs(crossing.tombstone_path())).unwrap();
    std::fs::create_dir(crossing_entry.join("payload")).unwrap();
    drop(crossing);

    std::fs::rename(f.abs("dir"), f.abs("dir-moved")).unwrap();
    std::fs::rename(f.abs("other"), f.abs("other-moved")).unwrap();
    let f = f.reopen();

    assert!(intents(&f.trash()).is_empty());
    assert_eq!(hidden_names(&f.abs("other-moved")).len(), 1);
    let mut listed = f.ws().trash_list().unwrap();
    listed.sort_by(|a, b| a.original_path.cmp(&b.original_path));
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(f.trash().join(&listed[1].id), crossing_entry);
    assert_eq!(listed[1].original_path, "other/notes");
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].original_path, "dir/notes");
    assert!(listed[0].is_dir);
    assert_eq!(listed[0].size, 14);
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A file in its entry reopens listed with a meta.json written from the
/// intent and the file, whether the entry had none or a corrupt one.
#[test]
fn the_replay_derives_a_file_payloads_meta_when_it_is_missing_or_corrupt() {
    let f = Fixture::new();
    let mut ids = Vec::new();
    for (rel, bytes, meta) in [
        ("dir/a.md", "alpha", None),
        ("dir/b.md", "bravo!", Some(r#"{"original_path":"#)),
    ] {
        f.write(rel, bytes);
        let (reservation, _plan) = f.reserve_and_plan(rel);
        let entry = f.trash().join(reservation.id());
        std::fs::rename(f.abs(rel), entry.join("payload")).unwrap();
        if let Some(meta) = meta {
            std::fs::write(entry.join("meta.json"), meta).unwrap();
        }
        ids.push(reservation.id().to_string());
    }

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    let mut listed = f.ws().trash_list().unwrap();
    listed.sort_by(|a, b| a.original_path.cmp(&b.original_path));
    let seen: Vec<_> = listed
        .iter()
        .map(|entry| {
            (
                entry.id.as_str(),
                entry.original_path.as_str(),
                entry.is_dir,
                entry.size,
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (ids[0].as_str(), "dir/a.md", false, 5),
            (ids[1].as_str(), "dir/b.md", false, 6)
        ]
    );
    for id in &ids {
        f.ws().trash_restore(id).unwrap();
    }
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert_eq!(std::fs::read(f.abs("dir/b.md")).unwrap(), b"bravo!");
}

/// A delete on one device whose source is in its entry, with something else
/// under its hidden name, reopens with that something under a visible name
/// and the source listed: no hidden name outlives a replay that could act.
#[test]
fn a_same_device_replay_with_the_payload_placed_leaves_nothing_hidden() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (reservation, _plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    std::fs::rename(f.abs("dir/notes"), f.trash().join(&id).join("payload")).unwrap();
    f.write(
        &format!("{}/theirs.md", reservation.tombstone_path()),
        "theirs",
    );
    drop(reservation);

    let f = f.reopen();
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert_eq!(
        std::fs::read(f.abs("dir/notes/theirs.md")).unwrap(),
        b"theirs"
    );
    assert!(intents(&f.trash()).is_empty());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].size, 14);
}

/// A reservation made while another holds the lock of entry births, as a
/// sweep or an empty trash does while it removes an entry with no readable
/// meta.json, waits for it before it makes its entry, and then reserves as
/// usual.
#[test]
fn a_reservation_waits_for_the_lock_of_entry_births() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let trash = f.trash();
    let (events, event) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let births = trash::hold_entry_births(&trash);
        let _listening = trash::birth_waits::listen(&trash, {
            let events = events.clone();
            move || {
                let _ = events.send("waited");
            }
        });
        let reserving = scope.spawn({
            let events = events.clone();
            let workspace = Arc::clone(&f.workspace);
            move || {
                let reserved = workspace.reserve_removal("a.md");
                let _ = events.send("done");
                reserved
            }
        });

        let first = event.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(
            entry_dirs(&trash).is_empty(),
            "an entry was made under another's hold"
        );
        assert_eq!(first, "waited");
        drop(births);
        let reservation = reserving.join().unwrap().unwrap();
        let entry = trash.join(reservation.id());
        assert!(entry.join("delete-intent.json").is_file());
        assert!(entry.join("recover-me.txt").is_file());
        f.ws().discard_removal(reservation).unwrap();
    });
    assert!(entry_dirs(&trash).is_empty());
}

/// A trash entry removed from under a reservation, before its probe or
/// before its removal is issued, is an `Io` error about the trash, never
/// `NotFound`, which reads as the source missing; the source stays.
#[test]
fn a_trash_entry_gone_from_under_a_removal_is_an_io_error() {
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let mut reservation = f.ws().reserve_removal("dir/a.md").unwrap();
    std::fs::remove_dir_all(f.trash().join(reservation.id())).unwrap();
    match f.ws().plan_removal(&mut reservation, &|| false) {
        Err(ChanError::Io(message)) => assert!(message.contains("trash entry"), "{message}"),
        other => panic!("{other:?}"),
    }
    f.ws().discard_removal(reservation).unwrap();

    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    std::fs::remove_dir_all(f.trash().join(reservation.id())).unwrap();
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    assert!(matches!(failure.error, ChanError::Io(_)), "{failure:?}");
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// A meta.json that lands and then answers an error is unlinked before the
/// folder goes back. Here the folder can only reach its hidden name: its
/// name is taken and every name beside it is refused. At the next open,
/// its name free again, it is back there, and nothing is listed.
#[cfg(unix)]
#[test]
fn a_meta_that_lands_and_then_fails_is_unlinked_and_the_folder_returns_at_the_next_open() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::new();
    let rel = "dir/notes".to_string();
    let before = f.seed_folder(&rel);
    let (reservation, plan) = f.reserve_and_plan(&rel);
    let entry = f.trash().join(reservation.id());
    trash::inject_test_meta_failure_after_landing(&f.trash(), Some(&f.abs(&rel)));
    // Without the native call a folder moves by a look and a rename: the
    // payload's move back under the hidden name goes through, and the move
    // to the first free name beside the taken one is refused.
    let arm = hooks::force(Arm::Link);
    hooks::at(Point::DirWindow, || Ok(()));
    hooks::at(Point::DirWindow, || {
        Err(std::io::Error::other("no name beside it can be taken"))
    });
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    drop(arm);
    assert_eq!(failure.content, RemovalContent::AtTombstone);
    assert!(
        !entry.join("meta.json").exists(),
        "a meta.json beside no payload stayed"
    );
    assert!(entry.join("delete-intent.json").is_file());
    assert_eq!(hidden_names(&f.abs("dir")).len(), 1);
    std::fs::remove_dir_all(f.abs(&rel)).unwrap();

    let f = f.reopen();
    assert_eq!(files_below(&f.abs(&rel)), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(f.ws().trash_list().unwrap().is_empty());
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// The replay reads an entry with no payload as nothing moved, whatever its
/// meta.json says: a source under the hidden name goes back to its name, and
/// an entry whose meta.json sits beside no payload is never listed. Each
/// keeps its intent: a meta.json is not the reservation's to discard.
#[test]
fn the_replay_reads_no_payload_as_nothing_moved_whatever_meta_says() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    let hidden = f.trash().join(reservation.id());
    std::fs::rename(f.abs("dir/notes"), f.abs(reservation.tombstone_path())).unwrap();
    trash::write_meta(&hidden, "dir/notes", 14, true).unwrap();
    drop(reservation);
    f.write("dir/a.md", "alpha");
    let reservation = f.ws().reserve_removal("dir/a.md").unwrap();
    let ghost = f.trash().join(reservation.id());
    trash::write_meta(&ghost, "dir/a.md", 5, false).unwrap();
    drop(reservation);

    let f = f.reopen();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(
        f.ws().trash_list().unwrap().is_empty(),
        "an entry with no payload is listed"
    );
    let mut kept = intents(&f.trash());
    kept.sort();
    let mut planted = vec![hidden, ghost];
    planted.sort();
    assert_eq!(kept, planted);
}

/// An entry that holds more than its reservation put there (here a private
/// `.chan-write-` name, as the no-replace fallback leaves a moved file when
/// it cannot finish putting it back) is kept by a discard and by the
/// replay: what is in it may be the only copy of a file.
#[test]
fn the_replay_and_a_discard_keep_an_entry_that_holds_more_than_its_reservation() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    let entry = f.trash().join(reservation.id());
    std::fs::write(entry.join(".chan-write-x"), "moved").unwrap();
    f.ws().discard_removal(reservation).unwrap();
    assert_eq!(
        std::fs::read(entry.join(".chan-write-x")).unwrap(),
        b"moved"
    );
    assert!(entry.join("delete-intent.json").is_file());

    let f = f.reopen();
    assert_eq!(
        std::fs::read(entry.join(".chan-write-x")).unwrap(),
        b"moved"
    );
    assert!(entry.join("delete-intent.json").is_file());
    assert!(entry.join("recover-me.txt").is_file());
    assert!(f.abs("dir/notes/a.md").is_file());
}

/// A marker that cannot be unlinked once the meta.json has landed keeps the
/// intent with it, at the removal and at each replay, so the next open comes
/// back to the entry; once the marker can go, the entry is an ordinary one.
#[test]
fn a_marker_that_cannot_be_unlinked_keeps_the_intent() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    let entry = f.trash().join(&id);
    let marker = entry.join("recover-me.txt");
    let _hook = removal_hooks::at(&f.abs("dir/notes"), Step::MetaPublished, {
        let marker = marker.clone();
        move || {
            std::fs::remove_file(&marker).unwrap();
            std::fs::create_dir(&marker).unwrap();
            std::fs::write(marker.join("held"), "held").unwrap();
        }
    });
    let issued = f.ws().remove_planned(&plan, reservation).unwrap();
    assert!(issued.is_complete());
    assert!(
        entry.join("delete-intent.json").is_file(),
        "the removal dropped the intent and kept the marker"
    );

    let f = f.reopen();
    assert!(
        entry.join("delete-intent.json").is_file(),
        "the replay dropped the intent and kept the marker"
    );
    assert!(f.ws().trash_list().unwrap().is_empty());

    std::fs::remove_dir_all(&marker).unwrap();
    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    let listed = f.ws().trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);

    // The marker gone and the intent refused: still a finished removal.
    f.write("dir/a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    let entry = f.trash().join(reservation.id());
    let _hook = removal_hooks::at(&f.abs("dir/a.md"), Step::MetaPublished, {
        let intent = entry.join("delete-intent.json");
        move || {
            std::fs::remove_file(&intent).unwrap();
            std::fs::create_dir(&intent).unwrap();
            std::fs::write(intent.join("held"), "held").unwrap();
        }
    });
    let issued = f.ws().remove_planned(&plan, reservation).unwrap();
    assert!(issued.is_complete());
    assert!(!entry.join("recover-me.txt").exists());
}

/// A forget whose deadline has already passed reads no path of the index:
/// its walk of the index's paths stops at once (`Busy`), so nothing is
/// dropped there, every lock free as it is; the graph's free writer is taken
/// at its first try.
#[test]
fn forgetting_past_its_deadline_reads_no_index_path() {
    let f = indexed_fixture();
    remove_now(&f, "notes");
    let forgot = f.ws().forget_removed("notes", Instant::now());
    assert_eq!(
        forgot,
        ForgetRemoved {
            graph: Forgot::Done,
            index: Forgot::Busy
        }
    );
    // A commit for whatever the forget queued.
    f.ws().index().unwrap().forget("none.md").unwrap();
    assert_eq!(
        f.ws().indexed_paths().unwrap(),
        ["kept.md", "notes/a.md", "notes/sub/b.md"]
    );
}

/// The plan's walk of a folder replaced by a link after the plan's look
/// counts the link and walks nothing it points at.
#[cfg(unix)]
#[test]
fn the_plan_walk_follows_no_link_at_its_root() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    seed_folder(outside.path());
    std::os::unix::fs::symlink(outside.path(), f.abs("link")).unwrap();
    assert_eq!(
        super::removal::walk_folder(&f.abs("link"), &|| false).unwrap(),
        (0, 1, 0)
    );
}

/// A path any of whose names is in the reserved namespace (another
/// removal's hidden name, a writer's temporary, or a name under either) is
/// refused by name before any trash work, whether or not anything is there.
#[test]
fn reserving_a_path_through_the_reserved_namespace_is_protected() {
    let f = Fixture::new();
    f.write("dir/.chan-trash-del-1/a.md", "moving");
    f.write("dir/.chan-write-x", "temp");
    for rel in [
        "dir/.chan-trash-del-1",
        "dir/.chan-trash-del-1/a.md",
        "dir/.chan-write-x",
        ".chan-trash-del-2/gone.md",
    ] {
        match f.ws().reserve_removal(rel) {
            Err(ChanError::ProtectedPath(path)) => assert_eq!(path, rel),
            other => panic!("{rel}: {other:?}"),
        }
    }
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// A first rename refused (a folder's to its hidden name, a file's into its
/// entry; here because the folder that holds the source turned read-only
/// after the checks) answers `InPlace` with the source at its name and the
/// entry discarded.
#[cfg(unix)]
#[test]
fn a_refused_first_rename_answers_in_place_with_the_entry_discarded() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    f.write("dir/a.md", "alpha");
    for rel in ["dir/notes", "dir/a.md"] {
        let (reservation, plan) = f.reserve_and_plan(rel);
        let (renamed, _hooks) = note_renames(&f, rel);
        let _hook = removal_hooks::at(&f.abs(rel), Step::Checked, {
            let parent = f.abs("dir");
            move || set_mode(&parent, 0o555)
        });
        let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
        set_mode(&f.abs("dir"), 0o755);
        assert!(!renamed.load(Ordering::SeqCst), "{rel} was renamed");
        assert_eq!(
            failure.content,
            RemovalContent::InPlace,
            "{rel}: {failure:?}"
        );
        assert!(entry_dirs(&f.trash()).is_empty(), "{rel}");
        assert!(hidden_names(&f.abs("dir")).is_empty(), "{rel}");
    }
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
}

/// The replay acts on an intent only where it names its own entry and that
/// entry's hidden name: one naming another id, or another hidden name, is
/// left as it is, and so is the folder under the hidden name it gives.
#[test]
fn the_replay_leaves_an_intent_that_names_another_entry() {
    let f = Fixture::new();
    f.write("dir/.chan-trash-del-other/a.md", "hidden");
    let mut planted = Vec::new();
    for (entry_id, trash_id) in [
        ("0000000000000000071", "other"),
        ("0000000000000000072", "0000000000000000072"),
    ] {
        let entry = f.trash().join(entry_id);
        std::fs::create_dir_all(&entry).unwrap();
        let mut intent =
            trash::DeleteIntent::new("other", "dir/notes", trash::IntentMode::SameDevice);
        intent.trash_id = trash_id.into();
        trash::write_intent(&entry, &intent).unwrap();
        planted.push(entry);
    }

    let f = f.reopen();
    for entry in &planted {
        assert!(
            entry.join("delete-intent.json").is_file(),
            "{}",
            entry.display()
        );
    }
    assert_eq!(
        std::fs::read(f.abs("dir/.chan-trash-del-other/a.md")).unwrap(),
        b"hidden"
    );
    assert!(!f.abs("dir/notes").exists());
}

/// A refused meta.json for a file sends the file back to its name with its
/// bytes, or beside it when another entry took the name meanwhile, and
/// discards the entry.
#[test]
fn a_refused_meta_puts_a_file_back_or_beside_it() {
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    assert_eq!(failure.content, RemovalContent::InPlace);
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(entry_dirs(&f.trash()).is_empty());

    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    trash::inject_test_meta_write_failure(&f.trash(), Some(&f.abs("dir/a.md")));
    let failure = f.ws().remove_planned(&plan, reservation).unwrap_err();
    assert_eq!(
        failure.content,
        RemovalContent::MovedTo("dir/a copy.md".into())
    );
    assert_eq!(std::fs::read(f.abs("dir/a copy.md")).unwrap(), b"alpha");
    assert!(f.abs("dir/a.md/occupied").is_dir());
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// A discard cut short between its last two unlinks leaves the intent
/// alone, never the marker alone: the next open discards what is left, and
/// emptying the trash reports no entry kept for recovery.
#[test]
fn a_discard_cut_between_its_last_unlinks_leaves_what_an_open_discards() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let reservation = f.ws().reserve_removal("dir/notes").unwrap();
    let entry = f.trash().join(reservation.id());
    trash::reservation_faults::arm(&entry);
    assert!(f.ws().discard_removal(reservation).is_err());
    assert!(entry.is_dir(), "the discard was not cut short");

    let f = f.reopen();
    let report = f.ws().trash_empty().unwrap();
    assert_eq!(report.kept_for_recovery, 0, "{report:?}");
    assert!(entry_dirs(&f.trash()).is_empty());
}
