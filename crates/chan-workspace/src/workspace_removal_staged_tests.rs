use super::staged::seams;
use super::*;
use crate::library::Library;
use removal_hooks::Step;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

/// A workspace whose every removal crosses devices, unless it is plain,
/// with its startup recovery stopped, so nothing but the test touches its
/// tree or its trash.
struct Fixture {
    workspace: Arc<Workspace>,
    library: Library,
    root: TempDir,
    _config: TempDir,
    forced: Option<removal_hooks::Guard>,
}

impl Fixture {
    fn new() -> Self {
        Self::made(true)
    }

    /// A workspace whose removals cross devices only where they do.
    fn plain() -> Self {
        Self::made(false)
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

    /// Write `bytes` at `rel`, the file backdated ([`backdate`]).
    fn write(&self, rel: &str, bytes: &str) {
        let path = self.abs(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        backdate(&path);
    }

    fn seed_folder(&self, rel: &str) -> BTreeMap<String, Vec<u8>> {
        seed_folder(&self.abs(rel))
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

    /// `remove_verified` in batches of `batch` until none remain, answering
    /// the calls made.
    fn remove_all(&self, issued: &mut RemovalIssued, batch: usize) -> usize {
        let mut calls = 0;
        loop {
            calls += 1;
            assert!(calls < 1000, "the batches do not end");
            if self.ws().remove_verified(issued, batch).unwrap().remaining == 0 {
                return calls;
            }
        }
    }

    /// The hidden name of the removal `id` of a source in `dir`.
    fn tombstone(&self, dir: &str, id: &str) -> PathBuf {
        self.abs(dir)
            .join(format!("{}{id}", trash::TOMBSTONE_PREFIX))
    }

    fn listed(&self, id: &str) -> crate::trash::TrashEntry {
        self.ws()
            .trash_list()
            .unwrap()
            .into_iter()
            .find(|entry| entry.id == id)
            .unwrap_or_else(|| panic!("entry {id} is not listed"))
    }
}

/// A folder at `dir` holding nested files, a `.git` with a file in it and an
/// empty folder: seven entries, the folder included, 14 bytes, its files
/// backdated ([`backdate`]). Answers what is below it.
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
    backdate(dir);
    files_below(dir)
}

/// Set the modification time of every regular file at or under `path` an
/// hour back. A check judges a file by its marks only once its modification
/// time is older than the check by the stamp window, so a test that writes
/// a file and checks it at once backdates it rather than wait.
fn backdate(path: &Path) {
    let hour_ago = SystemTime::now() - Duration::from_secs(3_600);
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() {
            set_modified(entry.path(), hour_ago);
        }
    }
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

/// The names in `dir`, read with `std::fs::read_dir`, which hides nothing.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The names under the trash's hidden prefix in `dir`.
fn hidden_names(dir: &Path) -> Vec<String> {
    names_in(dir)
        .into_iter()
        .filter(|name| name.starts_with(trash::TOMBSTONE_PREFIX))
        .collect()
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

fn staged_json(entry: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(entry.join(trash::STAGED_FILE)).unwrap()).unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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

/// The stage mirrors the folder, control folder and empty folder included,
/// byte for byte, and `staged.json` has one entry per item; the workspace is
/// unchanged, and the stage lives outside the trash, where a sweep that
/// takes every expired entry leaves it and the entry alone.
#[test]
fn a_stage_mirrors_the_source_outside_the_trash_and_changes_nothing() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let around = names_in(&f.abs("dir"));
    let (_plan, staged) = f.stage("dir/notes");
    assert_eq!(staged.entry_count(), 7);
    assert_eq!(staged.size(), 14);
    assert!(staged.left_behind().is_empty());
    let stage = f.staging().join(staged.trash_id());
    let entry = f.trash().join(staged.trash_id());
    assert_eq!(files_below(&stage.join("payload")), before);
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert_eq!(names_in(&f.abs("dir")), around);

    let json = staged_json(&entry);
    assert_eq!(json["version"], 1);
    assert_eq!(json["is_dir"], true);
    assert_eq!(json["size"], 14);
    let entries = json["entries"].as_array().unwrap();
    let mut paths: Vec<&str> = entries
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        ["", ".git", ".git/HEAD", "a.md", "empty", "sub", "sub/b.md"]
    );
    for entry in entries {
        let path = entry["path"].as_str().unwrap();
        match &before.get(path) {
            Some(bytes) if bytes.as_slice() != b"/" => {
                assert_eq!(entry["kind"], "file", "{entry}");
                assert_eq!(entry["sha256"], sha256_hex(bytes), "{entry}");
                assert_eq!(entry["stamp"]["len"], bytes.len(), "{entry}");
                assert!(entry.get("drifted").is_none(), "{entry}");
            }
            _ => {
                assert_eq!(entry["kind"], "dir", "{entry}");
                assert!(entry["node"].is_object(), "{entry}");
            }
        }
    }

    assert!(!stage.starts_with(f.trash()));
    trash::sweep_expired(&f.trash(), 0).unwrap();
    assert!(stage.join("payload/a.md").is_file());
    assert!(entry.join(trash::STAGED_FILE).is_file());
    f.ws().discard_staged(staged).unwrap();
}

/// A staged file whose bytes no longer read back as the bytes copied fails
/// the stage with `Io`, leaving no stage, no entry and the source as it was.
#[test]
fn a_copy_that_does_not_read_back_fails_the_stage_and_leaves_nothing() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let _seam = seams::at(
        &f.abs("dir/notes/sub/b.md"),
        seams::Point::Readback,
        |staged| std::fs::write(staged, "BRAVO!").unwrap(),
    );
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    let error = f
        .ws()
        .stage_removal(&plan, reservation, &|| false)
        .unwrap_err();
    assert!(
        matches!(&error, ChanError::Io(message) if message.contains("read back")),
        "{error:?}"
    );
    assert!(!f.staging().join(&id).exists());
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A symlink is staged as a symlink with its target and removed from the
/// original once checked; a FIFO is left out, named, and stays in the part
/// of the original made visible at the end, while the entry restores the
/// rest with the symlink.
#[cfg(unix)]
#[test]
fn a_symlink_is_copied_as_one_and_a_fifo_stays_in_the_visible_rest() {
    let f = Fixture::new();
    let mut before = f.seed_folder("dir/notes");
    std::os::unix::fs::symlink("a.md", f.abs("dir/notes/link")).unwrap();
    before.insert("link".into(), b"/".to_vec());
    let fifo = std::ffi::CString::new(
        f.abs("dir/notes/pipe")
            .into_os_string()
            .into_encoded_bytes(),
    )
    .unwrap();
    // SAFETY: `fifo` is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);

    let (plan, staged) = f.stage("dir/notes");
    assert_eq!(staged.left_behind(), ["dir/notes/pipe"]);
    let id = staged.trash_id().to_string();
    let payload = f.staging().join(&id).join("payload");
    assert!(std::fs::symlink_metadata(payload.join("link"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read_link(payload.join("link")).unwrap(),
        Path::new("a.md")
    );
    assert!(!payload.join("pipe").exists());

    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        check,
        RemovalCheck {
            verified: 8,
            drifted: 0,
            uncertain: 0,
            extra: 1
        }
    );
    f.remove_all(&mut issued, 3);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(names_in(&f.abs("dir/notes copy")), ["pipe"]);
    use std::os::unix::fs::FileTypeExt as _;
    assert!(std::fs::symlink_metadata(f.abs("dir/notes copy/pipe"))
        .unwrap()
        .file_type()
        .is_fifo());
    assert!(hidden_names(&f.abs("dir")).is_empty());

    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert_eq!(
        std::fs::read_link(f.abs("dir/notes/link")).unwrap(),
        Path::new("a.md")
    );
}

/// A file written while it is staged is marked drifted in the manifest;
/// the check finds it drifted, its copy again is verified, and the removal
/// ends complete with the bytes it has now in the entry.
#[test]
fn a_file_written_while_it_is_staged_is_drifted_and_copied_again() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let source = f.abs("dir/notes/a.md");
    let _seam = seams::at(&source, seams::Point::Reading, {
        let source = source.clone();
        move |_| {
            std::fs::write(&source, "alpha, written").unwrap();
            backdate(&source);
        }
    });
    let (plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    let entry = f.trash().join(&id);
    let json = staged_json(&entry);
    let drifted: Vec<&str> = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["drifted"] == true)
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(drifted, ["a.md"]);

    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (6, 1, 0));
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (7, 0, 0));
    assert_eq!(
        std::fs::read(entry.join("payload/a.md")).unwrap(),
        b"alpha, written"
    );
    f.remove_all(&mut issued, 2);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(
        std::fs::read(f.abs("dir/notes/a.md")).unwrap(),
        b"alpha, written"
    );
}

/// A cancel or a source changed since the plan fails the stage with no stage
/// and no entry left; a discarded stage leaves nothing either; and a removal
/// on one device is refused a stage, its reservation discarded.
#[test]
fn a_cancelled_refused_or_discarded_stage_leaves_nothing() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");

    let asked = AtomicUsize::new(0);
    let cancelled = || asked.fetch_add(1, Ordering::Relaxed) >= 3;
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    let error = f
        .ws()
        .stage_removal(&plan, reservation, &cancelled)
        .unwrap_err();
    assert!(matches!(error, ChanError::Cancelled), "{error:?}");
    assert!(!f.staging().join(&id).exists());
    assert!(entry_dirs(&f.trash()).is_empty());

    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let id = reservation.id().to_string();
    std::fs::rename(f.abs("dir/notes"), f.abs("dir/moved")).unwrap();
    std::fs::create_dir(f.abs("dir/notes")).unwrap();
    let error = f
        .ws()
        .stage_removal(&plan, reservation, &|| false)
        .unwrap_err();
    assert!(
        matches!(
            error,
            ChanError::WriteConflict {
                current_mtime_ns: None
            }
        ),
        "{error:?}"
    );
    assert!(!f.staging().join(&id).exists());
    assert!(entry_dirs(&f.trash()).is_empty());
    std::fs::remove_dir(f.abs("dir/notes")).unwrap();
    std::fs::rename(f.abs("dir/moved"), f.abs("dir/notes")).unwrap();

    let (_plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    f.ws().discard_staged(staged).unwrap();
    assert!(!f.staging().join(&id).exists());
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(files_below(&f.abs("dir/notes")), before);

    let plain = Fixture::plain();
    plain.seed_folder("dir/notes");
    let (reservation, plan) = plain.reserve_and_plan("dir/notes");
    assert_eq!(reservation.mode(), RemovalMode::SameDevice);
    let error = plain
        .ws()
        .stage_removal(&plan, reservation, &|| false)
        .unwrap_err();
    assert!(matches!(error, ChanError::Io(_)), "{error:?}");
    assert!(entry_dirs(&plain.trash()).is_empty());
}

/// Publishing a stage takes a folder, or a file, to its hidden name, puts
/// the copy in the trash entry with its `meta.json`, keeps the marker and
/// the intent and removes the emptied stage; the removal is not complete
/// and its entry is not listed yet.
#[test]
fn publishing_a_stage_puts_the_original_under_its_hidden_name() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (issued, id) = f.publish("dir/notes");
    let entry = f.trash().join(&id);
    assert!(!issued.is_complete());
    assert_eq!(issued.mode(), RemovalMode::CrossDevice);
    assert!(issued.is_folder());
    assert!(!f.abs("dir/notes").exists());
    assert_eq!(files_below(&f.tombstone("dir", &id)), before);
    assert_eq!(files_below(&entry.join("payload")), before);
    assert!(entry.join("meta.json").is_file());
    assert!(entry.join("recover-me.txt").is_file());
    assert!(entry.join(trash::INTENT_FILE).is_file());
    assert!(!f.staging().join(&id).exists());
    assert!(f.ws().trash_list().unwrap().is_empty());

    f.write("dir/a.md", "alpha");
    let (issued, id) = f.publish("dir/a.md");
    let entry = f.trash().join(&id);
    assert!(!issued.is_complete());
    assert!(!issued.is_folder());
    assert!(!f.abs("dir/a.md").exists());
    assert_eq!(std::fs::read(f.tombstone("dir", &id)).unwrap(), b"alpha");
    assert_eq!(std::fs::read(entry.join("payload")).unwrap(), b"alpha");
    assert!(entry.join("meta.json").is_file());
    assert!(entry.join("recover-me.txt").is_file());
    assert!(entry.join(trash::INTENT_FILE).is_file());
    assert!(!f.staging().join(&id).exists());
}

/// A source replaced between the stage and its publication is a write
/// conflict with nothing moved and no entry, its stage left for the next
/// reservation to reclaim; so is a refused `meta.json`, which puts the
/// folder back at its name.
#[test]
fn a_stage_whose_source_drifted_or_whose_meta_is_refused_moves_nothing() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    std::fs::rename(f.abs("dir/notes"), f.abs("dir/moved")).unwrap();
    std::fs::create_dir(f.abs("dir/notes")).unwrap();
    let failure = f.ws().remove_staged(&plan, staged).unwrap_err();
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
    assert!(f.staging().join(&id).is_dir());
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(files_below(&f.abs("dir/notes")).is_empty());
    assert_eq!(files_below(&f.abs("dir/moved")), before);
    std::fs::remove_dir(f.abs("dir/notes")).unwrap();
    std::fs::rename(f.abs("dir/moved"), f.abs("dir/notes")).unwrap();

    let (plan, staged) = f.stage("dir/notes");
    assert!(
        !f.staging().join(&id).exists(),
        "the reservation reclaimed no stage"
    );
    let id = staged.trash_id().to_string();
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let failure = f.ws().remove_staged(&plan, staged).unwrap_err();
    assert_eq!(failure.content, RemovalContent::InPlace, "{failure:?}");
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(
        files_below(&f.staging().join(&id).join("payload")),
        before,
        "the copy went back to its stage"
    );
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// With nothing drifted, every entry verifies, batches of one remove the
/// original one entry per call, the hidden name last, and the release is
/// complete: the entry is listed and restores; the same for a file.
#[test]
fn a_checked_original_goes_in_batches_and_its_entry_restores() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        check,
        RemovalCheck {
            verified: 7,
            drifted: 0,
            uncertain: 0,
            extra: 0
        }
    );
    let mut remaining = 7;
    while remaining > 0 {
        let progress = f.ws().remove_verified(&mut issued, 1).unwrap();
        assert_eq!(progress.removed, 1, "{progress:?}");
        assert_eq!(progress.remaining, remaining - 1, "{progress:?}");
        remaining = progress.remaining;
        if remaining > 0 {
            assert!(
                f.tombstone("dir", &id).exists(),
                "the hidden name went first"
            );
        }
    }
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(!f.abs("dir/notes").exists());
    assert!(intents(&f.trash()).is_empty());
    assert!(!f.trash().join(&id).join("recover-me.txt").exists());
    let listed = f.listed(&id);
    assert_eq!(
        (listed.original_path.as_str(), listed.is_dir, listed.size),
        ("dir/notes", true, 14)
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);

    f.write("dir/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/a.md");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        (check.verified, check.drifted, check.uncertain, check.extra),
        (1, 0, 0, 0)
    );
    assert_eq!(
        f.ws().remove_verified(&mut issued, 1).unwrap(),
        RemovalProgress {
            removed: 1,
            remaining: 0
        }
    );
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    let listed = f.listed(&id);
    assert_eq!((listed.is_dir, listed.size), (false, 5));
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
}

/// A copy in the entry changed after publication, its length kept, makes its
/// file drifted by the digest alone: the original stays through a removal
/// until its copy again is good, and then goes.
#[test]
fn a_copy_changed_after_publication_is_copied_again_before_its_original_goes() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    let payload = f.trash().join(&id).join("payload");
    std::fs::write(payload.join("a.md"), "ALPHA").unwrap();

    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (6, 1, 0));
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(
        std::fs::read(f.tombstone("dir", &id).join("a.md")).unwrap(),
        b"alpha"
    );

    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (7, 0, 0));
    assert_eq!(std::fs::read(payload.join("a.md")).unwrap(), b"alpha");
    f.ws().verify_removal(&mut issued, &|| false).unwrap();
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A file written once after the check began is copied again and removed;
/// a file written again while it is copied again is uncertain, keeps its
/// first copy in the entry, is never copied a third time or unlinked, and
/// ends in the visible rest with the bytes it has; `staged.json` is never
/// rewritten.
#[test]
fn a_file_copied_again_once_goes_and_one_written_during_its_copy_stays() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/b.md", "bravo");
    let (plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    let entry = f.trash().join(&id);
    let manifest = std::fs::read(entry.join(trash::STAGED_FILE)).unwrap();
    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    let hidden = f.tombstone("dir", &id);
    let _verifying = removal_hooks::at(&f.abs("dir/notes"), Step::Verifying, {
        let hidden = hidden.clone();
        move || {
            std::fs::write(hidden.join("a.md"), "alpha 2").unwrap();
            std::fs::write(hidden.join("b.md"), "bravo 2").unwrap();
            backdate(&hidden);
        }
    });
    let _recopying = removal_hooks::at(&f.abs("dir/notes"), Step::Recopying, {
        let hidden = hidden.clone();
        move || std::fs::write(hidden.join("a.md"), "alpha 3!").unwrap()
    });

    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (1, 2, 0));
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (2, 0, 1));
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (2, 0, 1));
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (2, 0, 1));
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(std::fs::read(hidden.join("a.md")).unwrap(), b"alpha 3!");
    assert!(!hidden.join("b.md").exists());

    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(
        files_below(&f.abs("dir/notes copy")),
        BTreeMap::from([("a.md".to_string(), b"alpha 3!".to_vec())])
    );
    assert_eq!(
        std::fs::read(entry.join("payload/b.md")).unwrap(),
        b"bravo 2"
    );
    assert_eq!(
        std::fs::read(entry.join("payload/a.md")).unwrap(),
        b"alpha",
        "a torn read replaced the first copy"
    );
    assert_eq!(
        std::fs::read(entry.join(trash::STAGED_FILE)).unwrap(),
        manifest
    );
}

/// A file whose copy again verified and which is written once more is
/// uncertain at the next check, never drifted, so it is not copied a third
/// time: its copy keeps the bytes of the copy again and the file stays.
#[test]
fn a_file_that_differs_after_its_copy_again_is_never_copied_a_third_time() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let hidden = f.tombstone("dir", &id);
    let written = hidden.join("a.md");
    let _verifying = removal_hooks::at(&f.abs("dir/notes"), Step::Verifying, {
        let written = written.clone();
        move || {
            std::fs::write(&written, "alpha 2").unwrap();
            backdate(&written);
        }
    });
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (1, 1, 0));
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (2, 0, 0));
    std::fs::write(&written, "alpha 3").unwrap();
    backdate(&written);
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (1, 0, 1));
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (1, 0, 1));
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(std::fs::read(&written).unwrap(), b"alpha 3");
    let payload = f.trash().join(&id).join("payload/a.md");
    assert_eq!(std::fs::read(payload).unwrap(), b"alpha 2");
}

/// A removal leaves a file replaced after the check, a folder that gained an
/// entry and a folder replaced by another; each ends in the visible rest,
/// the replacement folder included.
#[test]
fn removal_leaves_what_was_replaced_or_filled_after_the_check() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 7);

    let hidden = f.tombstone("dir", &id);
    std::fs::write(hidden.join(".git/HEAD.new"), "ref").unwrap();
    std::fs::rename(hidden.join(".git/HEAD.new"), hidden.join(".git/HEAD")).unwrap();
    std::fs::write(hidden.join("empty/new.md"), "new").unwrap();
    std::fs::rename(hidden.join("sub"), hidden.join("sub-old")).unwrap();
    std::fs::create_dir(hidden.join("sub")).unwrap();

    f.remove_all(&mut issued, 2);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    let rest: BTreeMap<String, Vec<u8>> = [
        (".git", "/"),
        (".git/HEAD", "ref"),
        ("empty", "/"),
        ("empty/new.md", "new"),
        ("sub", "/"),
        ("sub-old", "/"),
        ("sub-old/b.md", "bravo!"),
    ]
    .into_iter()
    .map(|(path, bytes)| (path.to_string(), bytes.as_bytes().to_vec()))
    .collect();
    assert_eq!(files_below(&f.abs("dir/notes copy")), rest);
    assert!(hidden_names(&f.abs("dir")).is_empty());
}

/// An original with more folders than one call keeps open at once is
/// checked and removed whole, each folder opened again as it is needed.
#[test]
fn an_original_with_more_folders_than_a_call_holds_open_goes_whole() {
    let f = Fixture::new();
    for n in 0..80 {
        f.write(&format!("dir/notes/f{n:02}/deep/x.md"), "x");
    }
    let before = files_below(&f.abs("dir/notes"));
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        check,
        RemovalCheck {
            verified: 1 + 80 * 3,
            drifted: 0,
            uncertain: 0,
            extra: 0
        }
    );
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    assert!(hidden_names(&f.abs("dir")).is_empty());
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A release before any batch makes the whole original visible beside the
/// source's name, never at it, a further name on where another entry took
/// the first, and the entry is listed with the whole copy.
#[test]
fn a_release_before_any_batch_makes_the_whole_original_visible() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (issued, id) = f.publish("dir/notes");
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert!(!f.abs("dir/notes").exists());
    assert_eq!(files_below(&f.abs("dir/notes copy")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(f.listed(&id).size, 14);
    assert_eq!(files_below(&f.trash().join(&id).join("payload")), before);

    let before = f.seed_folder("dir/other");
    let (issued, _id) = f.publish("dir/other");
    std::fs::create_dir(f.abs("dir/other copy")).unwrap();
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/other copy 2".into())
    );
    assert_eq!(files_below(&f.abs("dir/other copy 2")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());

    f.write("dir/a.md", "alpha");
    let (issued, _id) = f.publish("dir/a.md");
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/a copy.md".into())
    );
    assert_eq!(std::fs::read(f.abs("dir/a copy.md")).unwrap(), b"alpha");
}

/// A batch whose unlink is refused answers the error; the release after it
/// still makes the rest visible and finishes the entry.
#[cfg(unix)]
#[test]
fn a_release_after_a_failed_batch_makes_the_rest_visible() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    f.ws().verify_removal(&mut issued, &|| false).unwrap();
    let sub = f.tombstone("dir", &id).join("sub");
    set_mode(&sub, 0o555);
    let failed = f.ws().remove_verified(&mut issued, usize::MAX);
    set_mode(&sub, 0o755);
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(
        std::fs::read(f.abs("dir/notes copy/sub/b.md")).unwrap(),
        b"bravo!"
    );
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(files_below(&f.trash().join(&id).join("payload")), before);
}

/// Copies again that change the payload's size are written to `meta.json`
/// at the release, which keeps the deletion time the publication wrote.
#[test]
fn a_release_writes_the_size_copies_again_changed_and_keeps_the_deletion_time() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    let hidden = f.tombstone("dir", &id);
    let _verifying = removal_hooks::at(&f.abs("dir/notes"), Step::Verifying, move || {
        std::fs::write(hidden.join("a.md"), "alpha, longer").unwrap();
        backdate(&hidden.join("a.md"));
    });
    f.ws().verify_removal(&mut issued, &|| false).unwrap();
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 7);
    f.remove_all(&mut issued, usize::MAX);
    // An hour back: older than the publication, and inside the retention
    // the listing's sweep keeps.
    let deleted_at = trash::now_secs() - 3_600;
    issued.staged.as_mut().unwrap().deleted_at = deleted_at;
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    let listed = f.listed(&id);
    assert_eq!(listed.size, 14 - 5 + 13);
    assert_eq!(listed.deleted_at, deleted_at);
}

/// A release whose rename is refused answers the error and keeps the
/// intent, so the replay at the next open finishes the removal.
#[cfg(unix)]
#[test]
fn a_refused_release_keeps_the_intent_for_the_replay() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (issued, id) = f.publish("dir/notes");
    let entry = f.trash().join(&id);
    set_mode(&f.abs("dir"), 0o555);
    let refused = f.ws().release_leftovers(issued);
    set_mode(&f.abs("dir"), 0o755);
    assert!(refused.is_err(), "{refused:?}");
    assert!(entry.join(trash::INTENT_FILE).is_file());
    assert_eq!(hidden_names(&f.abs("dir")).len(), 1);

    let f = f.reopen();
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(!f.abs("dir/notes").exists());
    assert!(intents(&f.trash()).is_empty());
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

#[cfg(unix)]
const KILL_CONFIG: &str = "CHAN_TEST_STAGED_KILL_CONFIG";
#[cfg(unix)]
const KILL_ROOT: &str = "CHAN_TEST_STAGED_KILL_ROOT";

/// Run the test `name` again in a child process, which removes `dir/notes`
/// across devices (stage, publish, check, batches of one) and aborts at
/// `step`; then reopen the workspace in this process and answer it with the
/// folder's content from before. In the child, the removal itself, which
/// never returns.
#[cfg(unix)]
fn killed_at(name: &str, step: Step) -> (Fixture, BTreeMap<String, Vec<u8>>) {
    use std::os::unix::process::ExitStatusExt as _;

    if let Some(config) = std::env::var_os(KILL_CONFIG) {
        let root = PathBuf::from(std::env::var_os(KILL_ROOT).unwrap());
        let library = Library::open_at(PathBuf::from(config)).unwrap();
        let workspace = library.open_workspace(&root).unwrap();
        workspace.stop_open_recovery();
        let _forced = removal_hooks::force_cross_device(&workspace);
        let _kill = removal_hooks::at(&workspace.root().join("dir/notes"), step, || {
            std::process::abort()
        });
        let mut reservation = workspace.reserve_removal("dir/notes").unwrap();
        let plan = workspace.plan_removal(&mut reservation, &|| false).unwrap();
        let staged = workspace
            .stage_removal(&plan, reservation, &|| false)
            .unwrap();
        let mut issued = workspace.remove_staged(&plan, staged).unwrap();
        workspace.verify_removal(&mut issued, &|| false).unwrap();
        while workspace.remove_verified(&mut issued, 1).unwrap().remaining > 0 {}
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
    (Fixture::opened(library, root, config, true), before)
}

/// After a kill and a reopen every original file is in the one trash entry
/// for the folder, restorable, or in a visible folder at or beside its
/// name, never in neither; nothing is under the hidden name (read with
/// `std::fs::read_dir`), no entry holds an intent and no stage is left.
#[cfg(unix)]
fn assert_nothing_lost(f: &Fixture, before: &BTreeMap<String, Vec<u8>>) {
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    let stages = match std::fs::read_dir(f.staging()) {
        Ok(stages) => stages.count(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(stages, 0, "a stage outlived the replay");
    let entries: Vec<_> = f
        .ws()
        .trash_list()
        .unwrap()
        .into_iter()
        .filter(|entry| entry.original_path == "dir/notes")
        .collect();
    let [entry] = entries.as_slice() else {
        panic!("not one entry for the folder: {entries:?}");
    };
    let payload = files_below(&f.trash().join(&entry.id).join("payload"));
    let visible: BTreeMap<String, Vec<u8>> = names_in(&f.abs("dir"))
        .into_iter()
        .flat_map(|name| files_below(&f.abs("dir").join(name)))
        .collect();
    for (path, bytes) in before {
        assert!(
            payload.get(path) == Some(bytes) || visible.get(path) == Some(bytes),
            "{path} is in neither the entry nor a visible folder"
        );
    }
    let rest = f.abs("dir/rest");
    if f.abs("dir/notes").exists() {
        std::fs::rename(f.abs("dir/notes"), &rest).unwrap();
    }
    f.ws().trash_restore(&entry.id).unwrap();
    assert_eq!(&files_below(&f.abs("dir/notes")), before);
}

#[cfg(unix)]
#[test]
fn a_kill_with_the_copy_placed_and_no_meta_reopens_to_one_restorable_entry() {
    let (f, before) = killed_at(
        "workspace::removal::staged_tests::a_kill_with_the_copy_placed_and_no_meta_reopens_to_one_restorable_entry",
        Step::PayloadPlaced,
    );
    assert!(!f.abs("dir/notes").exists(), "the checked original stayed");
    assert_nothing_lost(&f, &before);
}

#[cfg(unix)]
#[test]
fn a_kill_after_a_batch_reopens_to_one_restorable_entry() {
    let (f, before) = killed_at(
        "workspace::removal::staged_tests::a_kill_after_a_batch_reopens_to_one_restorable_entry",
        Step::BatchRemoved,
    );
    assert!(!f.abs("dir/notes").exists(), "the checked original stayed");
    assert_nothing_lost(&f, &before);
}

/// A replay whose `staged.json` does not read removes nothing of the
/// original and makes it visible whole, beside the source's name.
#[test]
fn the_replay_with_an_unreadable_manifest_makes_the_whole_original_visible() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (issued, id) = f.publish("dir/notes");
    let entry = f.trash().join(&id);
    std::fs::write(entry.join(trash::STAGED_FILE), "{not json").unwrap();
    drop(issued);

    let f = f.reopen();
    assert!(!f.abs("dir/notes").exists());
    assert_eq!(files_below(&f.abs("dir/notes copy")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(f.listed(&id).size, 14);
    assert_eq!(files_below(&entry.join("payload")), before);
}

#[test]
fn the_staged_removal_types_are_send_and_static() {
    fn assert_send_static<T: Send + 'static>() {}
    assert_send_static::<StagedRemoval>();
    assert_send_static::<RemovalIssued>();
    assert_send_static::<RemovalCheck>();
    assert_send_static::<RemovalProgress>();
    assert_send_static::<RemovalRelease>();
}

/// A file removed alone, written after its publication with the same length
/// and its modification time set back, keeps the marks the check compares
/// for it except its change time, which its own rename moved: its digest
/// makes it drifted, nothing of it goes, and its copy again does.
#[test]
fn a_file_rewritten_alone_with_its_time_set_back_is_drifted_by_its_digest() {
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/a.md");
    let hidden = f.tombstone("dir", &id);
    let modified = std::fs::metadata(&hidden).unwrap().modified().unwrap();
    std::fs::write(&hidden, "ALPHA").unwrap();
    set_modified(&hidden, modified);

    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (0, 1, 0));
    assert_eq!(
        f.ws().remove_verified(&mut issued, 1).unwrap(),
        RemovalProgress {
            removed: 0,
            remaining: 0
        }
    );
    assert_eq!(std::fs::read(&hidden).unwrap(), b"ALPHA");

    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (1, 0, 0));
    f.remove_all(&mut issued, 1);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"ALPHA");
}

/// A file whose marks match but whose modification time is not older than
/// its check by the stamp window (here ahead of the clock, as a just
/// written file on a coarse filesystem may read) cannot be shown unchanged
/// by its marks: it is drifted, uncertain after its copy again, and stays
/// through the round, while its neighbour goes.
#[test]
fn a_file_modified_too_recently_for_its_marks_is_not_removed_in_that_round() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/b.md", "bravo");
    set_modified(
        &f.abs("dir/notes/b.md"),
        SystemTime::now() + Duration::from_secs(3_600),
    );
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (2, 1, 0));
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (2, 0, 1));
    f.remove_all(&mut issued, usize::MAX);
    let hidden = f.tombstone("dir", &id);
    assert_eq!(std::fs::read(hidden.join("b.md")).unwrap(), b"bravo");
    assert!(!hidden.join("a.md").exists());
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(
        files_below(&f.abs("dir/notes copy")),
        BTreeMap::from([("b.md".to_string(), b"bravo".to_vec())])
    );
}

/// A file written in place while its bytes are hashed, its length kept and
/// its modification time set back, as a coarse timestamp would show it, is
/// drifted: its handle's marks after the hash are not the marks before it.
#[test]
fn a_file_written_while_it_is_hashed_is_drifted() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/b.md", "bravo");
    let (mut issued, id) = f.publish("dir/notes");
    let written = f.tombstone("dir", &id).join("a.md");
    let key = Path::new("dir")
        .join(format!("{}{id}", trash::TOMBSTONE_PREFIX))
        .join("a.md");
    let _seam = seams::at(&key, seams::Point::Hashed, {
        let written = written.clone();
        move |_| {
            let modified = std::fs::metadata(&written).unwrap().modified().unwrap();
            std::fs::write(&written, "ALPHA").unwrap();
            set_modified(&written, modified);
        }
    });
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted, check.uncertain), (2, 1, 0));
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(std::fs::read(&written).unwrap(), b"ALPHA");
}

/// A file of a folder written in place after its check, with its length
/// kept and its modification time set back, is not the file checked: its
/// change time moved, so the removal leaves it with the bytes it has.
#[test]
fn a_file_written_after_its_check_with_its_time_set_back_is_left() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/b.md", "bravo");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 3);
    let written = f.tombstone("dir", &id).join("a.md");
    let modified = std::fs::metadata(&written).unwrap().modified().unwrap();
    std::fs::write(&written, "ALPHA").unwrap();
    set_modified(&written, modified);
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(std::fs::read(&written).unwrap(), b"ALPHA");
    assert!(!f.tombstone("dir", &id).join("b.md").exists());
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(
        std::fs::read(f.abs("dir/notes copy/a.md")).unwrap(),
        b"ALPHA"
    );
}

/// A file renamed onto a verified name is left: before the removal's look
/// at the name it is not the file checked; between that look and the unlink
/// it is taken aside with the name, judged there, and given the name back.
/// Its neighbour goes, and no private name is left.
#[test]
fn a_file_renamed_onto_a_verified_name_is_put_back_not_unlinked() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/b.md", "bravo");
    f.write("dir/notes/c.md", "charlie");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 4);
    let hidden = f.tombstone("dir", &id);
    let rename_onto = |hidden: &Path, leaf: &str, bytes: &str| {
        std::fs::write(hidden.join("other"), bytes).unwrap();
        std::fs::rename(hidden.join("other"), hidden.join(leaf)).unwrap();
    };
    rename_onto(&hidden, "c.md", "other c");
    let key = Path::new("dir")
        .join(format!("{}{id}", trash::TOMBSTONE_PREFIX))
        .join("a.md");
    let _seam = seams::at(&key, seams::Point::Unlinking, {
        let hidden = hidden.clone();
        move |_| rename_onto(&hidden, "a.md", "other a")
    });
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(names_in(&hidden), ["a.md", "c.md"]);
    assert_eq!(std::fs::read(hidden.join("a.md")).unwrap(), b"other a");
    assert_eq!(std::fs::read(hidden.join("c.md")).unwrap(), b"other c");
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
}

/// A source whose folder is gone at the replay, or is no longer a folder,
/// leaves its copy listed and restorable with no intent; the original stays
/// under its hidden name in the folder that moved.
#[test]
fn the_replay_with_the_source_folder_gone_makes_the_copy_restorable() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (issued, id) = f.publish("dir/notes");
    drop(issued);
    let other = f.seed_folder("top/notes");
    let (issued, other_id) = f.publish("top/notes");
    drop(issued);
    std::fs::rename(f.abs("dir"), f.abs("dir-old")).unwrap();
    std::fs::rename(f.abs("top"), f.abs("top-old")).unwrap();
    std::fs::write(f.abs("top"), "a file where the folder was").unwrap();

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(hidden_names(&f.abs("dir-old")).len(), 1);
    assert_eq!(hidden_names(&f.abs("top-old")).len(), 1);
    assert_eq!(f.listed(&other_id).original_path, "top/notes");
    assert_eq!(
        files_below(&f.trash().join(&other_id).join("payload")),
        other
    );
    assert_eq!(f.listed(&id).original_path, "dir/notes");
    std::fs::create_dir(f.abs("dir")).unwrap();
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A copy keeps the permission bits of what it copied: an executable file
/// and a read-only folder, filled before its bits were set, come back with
/// theirs from the trash.
#[cfg(unix)]
#[test]
fn a_restored_copy_keeps_the_modes_of_its_files_and_folders() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let f = Fixture::new();
    f.write("dir/notes/run.sh", "#!/bin/sh\n");
    f.write("dir/notes/ro/x.md", "x");
    set_mode(&f.abs("dir/notes/run.sh"), 0o755);
    set_mode(&f.abs("dir/notes/ro"), 0o555);
    let (issued, id) = f.publish("dir/notes");
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    f.ws().trash_restore(&id).unwrap();
    let (run, ro) = (
        mode(&f.abs("dir/notes/run.sh")),
        mode(&f.abs("dir/notes/ro")),
    );
    set_mode(&f.abs("dir/notes/ro"), 0o755);
    set_mode(&f.abs("dir/notes copy/ro"), 0o755);
    assert_eq!((run, ro), (0o755, 0o555));
    assert_eq!(std::fs::read(f.abs("dir/notes/ro/x.md")).unwrap(), b"x");
}

/// Publishing a stage, and refusing one, walks no tree of the workspace,
/// its trash or its staging root: a refusal leaves its stage, and the next
/// reservation reclaims it.
#[test]
fn publishing_walks_no_tree_and_a_refused_stage_waits_for_the_next_reservation() {
    use crate::workspace::listing_limit_test_hooks;
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    f.seed_folder("dir/other");
    let walks = |f: &Fixture| {
        (
            listing_limit_test_hooks::walks_built(f.ws()),
            trash::tree_walks::under(&f.trash())
                + trash::tree_walks::under(f.workspace.root())
                + trash::tree_walks::under(&f.staging()),
        )
    };

    let (plan, staged) = f.stage("dir/notes");
    let before = walks(&f);
    f.ws().remove_staged(&plan, staged).unwrap();
    assert_eq!(walks(&f), before);

    let (plan, staged) = f.stage("dir/other");
    let id = staged.trash_id().to_string();
    std::fs::rename(f.abs("dir/other"), f.abs("dir/moved")).unwrap();
    std::fs::create_dir(f.abs("dir/other")).unwrap();
    let before = walks(&f);
    let failure = f.ws().remove_staged(&plan, staged).unwrap_err();
    assert_eq!(failure.content, RemovalContent::InPlace, "{failure:?}");
    assert_eq!(walks(&f), before);
    assert!(f.staging().join(&id).join("payload").is_dir());
    assert!(!f.trash().join(&id).exists());

    let reservation = f.ws().reserve_removal("dir/moved").unwrap();
    assert!(!f.staging().join(&id).exists());
    f.ws().discard_removal(reservation).unwrap();
}

/// A source swapped for another folder under the hidden name is judged
/// there and the substitute goes back to the source's name: a write
/// conflict, the content in place, no entry and no hidden name.
#[test]
fn a_judged_substitute_goes_back_to_the_source_name() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (plan, staged) = f.stage("dir/notes");
    let hidden = f.tombstone("dir", staged.trash_id());
    let _swap = removal_hooks::at(&f.abs("dir/notes"), Step::Tombstoned, {
        let moved = f.abs("dir/moved");
        move || {
            std::fs::rename(&hidden, moved).unwrap();
            std::fs::create_dir(&hidden).unwrap();
        }
    });
    let failure = f.ws().remove_staged(&plan, staged).unwrap_err();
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
    assert!(f.abs("dir/notes").is_dir());
    assert!(files_below(&f.abs("dir/notes")).is_empty());
    assert_eq!(files_below(&f.abs("dir/moved")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(entry_dirs(&f.trash()).is_empty());
}

/// A refused `meta.json` with the source's name taken meanwhile sends the
/// original beside it (`MovedTo`), the copy back into its stage and the
/// entry away; the next reservation reclaims the stage.
#[test]
fn a_refused_meta_with_the_name_taken_moves_the_original_beside_it() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    let _taken = removal_hooks::at(&f.abs("dir/notes"), Step::Tombstoned, {
        let notes = f.abs("dir/notes");
        move || std::fs::create_dir(notes).unwrap()
    });
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let failure = f.ws().remove_staged(&plan, staged).unwrap_err();
    assert_eq!(
        failure.content,
        RemovalContent::MovedTo("dir/notes copy".into()),
        "{failure:?}"
    );
    assert_eq!(files_below(&f.abs("dir/notes copy")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(files_below(&f.staging().join(&id).join("payload")), before);
    let reservation = f.ws().reserve_removal("dir/notes copy").unwrap();
    assert!(!f.staging().join(&id).exists());
    f.ws().discard_removal(reservation).unwrap();
}

/// A placement refused with no way back for the hidden name leaves the
/// content there (`AtTombstone`) with the stage, the intent and the marker
/// kept; the replay at the next open gives the folder its name back and
/// removes the stage and the entry.
#[cfg(unix)]
#[test]
fn a_refused_placement_with_no_way_back_keeps_the_stage_for_the_replay() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    let entry = f.trash().join(&id);
    let _locked = removal_hooks::at(&f.abs("dir/notes"), Step::Tombstoned, {
        let (entry, dir) = (entry.clone(), f.abs("dir"));
        move || {
            set_mode(&entry, 0o555);
            set_mode(&dir, 0o555);
        }
    });
    let failure = f.ws().remove_staged(&plan, staged);
    set_mode(&entry, 0o755);
    set_mode(&f.abs("dir"), 0o755);
    let failure = failure.unwrap_err();
    assert_eq!(failure.content, RemovalContent::AtTombstone, "{failure:?}");
    assert_eq!(files_below(&f.tombstone("dir", &id)), before);
    assert_eq!(files_below(&f.staging().join(&id).join("payload")), before);
    assert!(entry.join(trash::INTENT_FILE).is_file());
    assert!(entry.join("recover-me.txt").is_file());

    let f = f.reopen();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(entry_dirs(&f.trash()).is_empty());
    assert!(!f.staging().join(&id).exists());
}

/// A copy that cannot leave its entry after a refused `meta.json` waits
/// there for the replay (`InTrashForReplay`), with the original still under
/// its hidden name; the replay checks the original, removes it and leaves
/// one restorable entry, with no stage.
#[test]
fn a_copy_that_cannot_leave_its_entry_waits_for_the_replay_with_the_original_hidden() {
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    let _blocked = removal_hooks::at(&f.abs("dir/notes"), Step::PayloadPlaced, {
        let stage_payload = f.staging().join(&id).join("payload");
        move || std::fs::create_dir(stage_payload).unwrap()
    });
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let failure = f.ws().remove_staged(&plan, staged).unwrap_err();
    assert_eq!(
        failure.content,
        RemovalContent::InTrashForReplay,
        "{failure:?}"
    );
    assert_eq!(files_below(&f.tombstone("dir", &id)), before);
    assert_eq!(files_below(&f.trash().join(&id).join("payload")), before);
    assert!(f.trash().join(&id).join(trash::INTENT_FILE).is_file());

    let f = f.reopen();
    assert!(!f.abs("dir/notes").exists());
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    assert!(!f.staging().join(&id).exists());
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// After a kill before anything was published, a reopen finds the folder
/// at its name, as it was, with no entry for it, nothing under the hidden
/// name, no intent and no stage.
#[cfg(unix)]
fn assert_back_whole(f: &Fixture, before: &BTreeMap<String, Vec<u8>>) {
    assert_eq!(&files_below(&f.abs("dir/notes")), before);
    assert!(hidden_names(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    assert!(entry_dirs(&f.trash()).is_empty());
    let stages = match std::fs::read_dir(f.staging()) {
        Ok(stages) => stages.count(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(stages, 0, "a stage outlived the replay");
}

#[cfg(unix)]
#[test]
fn a_kill_once_staged_reopens_to_the_folder_at_its_name() {
    let (f, before) = killed_at(
        "workspace::removal::staged_tests::a_kill_once_staged_reopens_to_the_folder_at_its_name",
        Step::Staged,
    );
    assert_back_whole(&f, &before);
}

#[cfg(unix)]
#[test]
fn a_kill_at_the_hidden_name_reopens_to_the_folder_at_its_name() {
    let (f, before) = killed_at(
        "workspace::removal::staged_tests::a_kill_at_the_hidden_name_reopens_to_the_folder_at_its_name",
        Step::Tombstoned,
    );
    assert_back_whole(&f, &before);
}

#[cfg(unix)]
#[test]
fn a_kill_with_the_meta_published_reopens_to_one_restorable_entry() {
    let (f, before) = killed_at(
        "workspace::removal::staged_tests::a_kill_with_the_meta_published_reopens_to_one_restorable_entry",
        Step::MetaPublished,
    );
    assert!(!f.abs("dir/notes").exists(), "the checked original stayed");
    assert_nothing_lost(&f, &before);
}

/// The index of the last operation on `node` of kind `sync` in `ops`.
#[cfg(unix)]
fn last_sync(
    ops: &[crate::fs_ops::durability_hooks::Op],
    sync: fn(crate::fs_ops::durability_hooks::Node) -> crate::fs_ops::durability_hooks::Op,
    path: &Path,
) -> usize {
    let op = sync(crate::fs_ops::durability_hooks::node(path).unwrap());
    ops.iter()
        .rposition(|seen| *seen == op)
        .unwrap_or_else(|| panic!("{} was not synced", path.display()))
}

/// Staging syncs each file it copies through its handle and each folder
/// once what it holds is synced, then the stage; a copy again syncs its
/// file before the rename and its folder after.
#[cfg(unix)]
#[test]
fn staging_and_a_copy_again_sync_every_file_and_folder_they_make() {
    use crate::fs_ops::durability_hooks::{self, Op};
    use std::sync::Mutex;
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let ops = Arc::new(Mutex::new(Vec::new()));
    let observer = durability_hooks::observe({
        let ops = Arc::clone(&ops);
        move |op| {
            ops.lock().unwrap().push(op.clone());
            Ok(())
        }
    });
    let (plan, staged) = f.stage("dir/notes");
    drop(observer);
    let id = staged.trash_id().to_string();
    let stage = f.staging().join(&id);
    let payload = stage.join("payload");
    let seen = ops.lock().unwrap().clone();
    for entry in walkdir::WalkDir::new(&payload).contents_first(true) {
        let entry = entry.unwrap();
        let path = entry.path();
        let synced = if entry.file_type().is_file() {
            last_sync(&seen, Op::SyncFile, path)
        } else {
            last_sync(&seen, Op::SyncDir, path)
        };
        if path != payload {
            assert!(
                synced < last_sync(&seen, Op::SyncDir, path.parent().unwrap()),
                "{} was synced after its folder",
                path.display()
            );
        }
    }
    assert!(last_sync(&seen, Op::SyncDir, &payload) < last_sync(&seen, Op::SyncDir, &stage));
    let entry = f.trash().join(&id);

    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    let hidden = f.tombstone("dir", &id);
    let _verifying = removal_hooks::at(&f.abs("dir/notes"), Step::Verifying, move || {
        std::fs::write(hidden.join("a.md"), "alpha, again").unwrap();
        backdate(&hidden.join("a.md"));
    });
    f.ws().verify_removal(&mut issued, &|| false).unwrap();
    ops.lock().unwrap().clear();
    let observer = durability_hooks::observe({
        let ops = Arc::clone(&ops);
        move |op| {
            ops.lock().unwrap().push(op.clone());
            Ok(())
        }
    });
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    drop(observer);
    assert_eq!(check.verified, 7);
    let seen = ops.lock().unwrap().clone();
    let copy = entry.join("payload/a.md");
    assert!(
        last_sync(&seen, Op::SyncFile, &copy)
            < last_sync(&seen, Op::SyncDir, &entry.join("payload"))
    );
}

/// A staged removal and an issued one show counts and ids in their debug
/// form, never the manifest's entries.
#[test]
fn the_debug_form_of_a_removal_holds_no_entry_list() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (plan, staged) = f.stage("dir/notes");
    let shown = format!("{staged:?}");
    assert!(shown.contains(staged.trash_id()), "{shown}");
    assert!(!shown.contains("b.md"), "{shown}");
    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    f.ws().verify_removal(&mut issued, &|| false).unwrap();
    let shown = format!("{issued:?}");
    assert!(!shown.contains("b.md"), "{shown}");
    assert!(shown.contains("verified: 7"), "{shown}");
}

/// A tree deeper than a call holds folders open is staged, checked and
/// removed whole, each folder opened again by its identity as needed.
#[test]
fn a_tree_deeper_than_a_call_holds_open_is_staged_and_removed_whole() {
    let f = Fixture::new();
    let deep = format!("dir/notes/{}x.md", "d/".repeat(100));
    f.write(&deep, "x");
    f.write("dir/notes/d/side.md", "side");
    let before = files_below(&f.abs("dir/notes"));
    let (plan, staged) = f.stage("dir/notes");
    assert!(
        staged.left_behind().is_empty(),
        "{:?}",
        staged.left_behind()
    );
    assert_eq!(staged.entry_count(), 1 + 100 + 2);
    let id = staged.trash_id().to_string();
    let mut issued = f.ws().remove_staged(&plan, staged).unwrap();
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        (check.verified, check.drifted, check.uncertain),
        (103, 0, 0)
    );
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);
}

/// A check cancelled part way keeps the verdicts it gave: the entries it
/// verified are what `remaining` counts, and removable.
#[test]
fn a_cancelled_check_counts_what_it_verified_as_remaining() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/sub/b.md", "bravo");
    let (mut issued, id) = f.publish("dir/notes");
    // The source, then `a.md` with the one chunk of each of its two reads,
    // then the cancel at `sub`.
    let asked = AtomicUsize::new(0);
    let cancelled = || asked.fetch_add(1, Ordering::Relaxed) >= 4;
    let error = f.ws().verify_removal(&mut issued, &cancelled).unwrap_err();
    assert!(matches!(error, ChanError::Cancelled), "{error:?}");
    assert_eq!(
        f.ws().remove_verified(&mut issued, 1).unwrap(),
        RemovalProgress {
            removed: 1,
            remaining: 1
        }
    );
    let hidden = f.tombstone("dir", &id);
    assert!(!hidden.join("a.md").exists());
    assert_eq!(std::fs::read(hidden.join("sub/b.md")).unwrap(), b"bravo");
}

/// The replay removes the temporaries a crash left beside the copies, named
/// with the removal's own prefix, and nothing else: no file of the writer's
/// shape, and no folder.
#[test]
fn the_replay_removes_what_a_copy_again_left_and_only_that() {
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (issued, id) = f.publish("dir/notes");
    drop(issued);
    let entry = f.trash().join(&id);
    let prefix = format!("{}{id}.recopy-", trash::TOMBSTONE_PREFIX);
    let left = [
        entry.join(format!("{prefix}0")),
        entry.join(format!("payload/{prefix}1")),
        entry.join(format!("payload/sub/{prefix}6")),
    ];
    let kept = [
        entry.join("payload/.chan-write-kept"),
        entry.join("payload/.chan-write-1a2b-0000000000000002"),
        entry.join("payload/sub/.chan-write-new-1a2b-0000000000000003"),
        entry.join(format!(
            "payload/sub/{}0000000000000000001.recopy-6",
            trash::TOMBSTONE_PREFIX
        )),
    ];
    for path in left.iter().chain(&kept) {
        std::fs::write(path, "torn").unwrap();
    }
    let folder = entry.join(format!("payload/empty/{prefix}4"));
    std::fs::create_dir(&folder).unwrap();

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    for path in &left {
        assert!(!path.exists(), "{} is left", path.display());
    }
    for path in &kept {
        assert!(path.is_file(), "{} was removed", path.display());
    }
    assert!(folder.is_dir());
}

/// An empty trash, a sweep and a listing that look at a delete's entry while
/// it is being born, before its intent is written, and go on only once the
/// delete has published its copy and removed its originals: the empty trash
/// and the sweep read the entry again under the lock of entry births, the
/// listing reads its intent again after its `meta.json`, each finds the
/// delete in flight and leaves it, and the delete ends with its one
/// restorable entry.
#[cfg(unix)]
#[test]
fn a_trash_operation_that_looked_during_a_birth_leaves_the_delete() {
    use std::sync::mpsc::sync_channel;
    let wait = Duration::from_secs(30);
    for operation in ["empty", "sweep", "list"] {
        let f = Fixture::new();
        f.write("dir/sub/a", "only copy");
        let trash_dir = f.trash();
        std::fs::create_dir_all(&trash_dir).unwrap();
        // The delete's birth stops right after it made its entry's folder:
        // its intent not yet written, the lock held.
        let (born_tx, born) = sync_channel::<()>(0);
        let (go_tx, go) = sync_channel::<()>(0);
        let _birthing = trash::birth_waits::after_create(&trash_dir, move || {
            born_tx.send(()).unwrap();
            go.recv_timeout(wait).unwrap();
        });
        // The trash operation stops after its first look at the entry.
        let (looked_tx, looked) = sync_channel::<()>(0);
        let (resume_tx, resume) = sync_channel::<()>(0);
        let _pausing = trash::birth_waits::after_look(&trash_dir, move || {
            looked_tx.send(()).unwrap();
            resume.recv_timeout(wait).unwrap();
        });
        std::thread::scope(|scope| {
            let workspace = &f.workspace;
            let deleting = scope.spawn(move || {
                let mut reservation = workspace.reserve_removal("dir").unwrap();
                let id = reservation.id().to_string();
                let plan = workspace.plan_removal(&mut reservation, &|| false).unwrap();
                let staged = workspace
                    .stage_removal(&plan, reservation, &|| false)
                    .unwrap();
                let mut issued = workspace.remove_staged(&plan, staged).unwrap();
                let check = workspace.verify_removal(&mut issued, &|| false).unwrap();
                assert_eq!(check.verified, 3, "{check:?}");
                while workspace.remove_verified(&mut issued, 1).unwrap().remaining > 0 {}
                (issued, id)
            });
            born.recv_timeout(wait).unwrap();
            let trash_dir = &trash_dir;
            let operating = scope.spawn(move || match operation {
                "empty" => trash::purge_all(trash_dir).unwrap().removed,
                "sweep" => {
                    trash::sweep_expired(trash_dir, -3_600).unwrap();
                    0
                }
                _ => trash::list(trash_dir).unwrap().len(),
            });
            looked.recv_timeout(wait).unwrap();
            go_tx.send(()).unwrap();
            let (issued, id) = deleting.join().unwrap();
            let entry = trash_dir.join(&id);
            assert!(entry.join(trash::INTENT_FILE).is_file(), "{operation}");
            assert!(!f.abs("dir").exists(), "{operation}");
            resume_tx.send(()).unwrap();
            let answered = operating.join().unwrap();

            assert_eq!(answered, 0, "{operation}: it reached the delete in flight");
            assert_eq!(
                std::fs::read(entry.join("payload/sub/a")).ok().as_deref(),
                Some(&b"only copy"[..]),
                "{operation}: the only copy is gone"
            );
            assert_eq!(
                f.ws().release_leftovers(issued).unwrap(),
                RemovalRelease::Complete
            );
            f.ws().trash_restore(&id).unwrap();
            assert_eq!(std::fs::read(f.abs("dir/sub/a")).unwrap(), b"only copy");
        });
    }
}

/// Append `bytes` to the file at `path`, as a program writing to it does.
fn append(path: &Path, bytes: &str) {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes.as_bytes())
        .unwrap();
}

/// The seam key of the entry at `below` under the hidden name of the
/// removal `id` of a source in `dir`.
fn under_hidden(dir: &str, id: &str, below: &str) -> PathBuf {
    let hidden = Path::new(dir).join(format!("{}{id}", trash::TOMBSTONE_PREFIX));
    if below.is_empty() {
        hidden
    } else {
        hidden.join(below)
    }
}

/// A restore whose rename back is refused makes the payload again by a
/// copy: the symlink a symlink, the files and the folders with their
/// permission bits, a read-only folder filled before it gets its own, and
/// the payload, read-only folder and all, removed only then.
#[cfg(unix)]
#[test]
fn a_restore_by_copy_brings_back_links_and_modes_before_the_payload_goes() {
    use std::os::unix::fs::{symlink, PermissionsExt as _};
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let f = Fixture::new();
    f.write("dir/notes/private/x", "stable");
    f.write("dir/notes/ro/y.md", "kept");
    f.write("dir/notes/run.sh", "#!/bin/sh\n");
    symlink("private/x", f.abs("dir/notes/link")).unwrap();
    set_mode(&f.abs("dir/notes/run.sh"), 0o755);
    set_mode(&f.abs("dir/notes/private"), 0o700);
    set_mode(&f.abs("dir/notes/ro"), 0o555);
    let (issued, id) = f.publish("dir/notes");
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    let entry = f.trash().join(&id);
    assert!(entry.join("payload/ro/y.md").is_file());

    let forced = trash::restore_copies::force(&f.trash());
    let restored = f.ws().trash_restore(&id);
    drop(forced);
    let link = std::fs::read_link(f.abs("dir/notes/link")).ok();
    let modes = (
        mode(&f.abs("dir/notes/private")),
        mode(&f.abs("dir/notes/ro")),
        mode(&f.abs("dir/notes/run.sh")),
    );
    for folder in ["dir/notes/ro", "dir/notes copy/ro"] {
        set_mode(&f.abs(folder), 0o755);
    }
    restored.unwrap();
    assert_eq!(
        link.map(PathBuf::into_os_string),
        Some("private/x".into()),
        "the symlink did not come back as one"
    );
    assert_eq!(modes, (0o700, 0o555, 0o755));
    assert_eq!(
        std::fs::read(f.abs("dir/notes/private/x")).unwrap(),
        b"stable"
    );
    assert_eq!(std::fs::read(f.abs("dir/notes/ro/y.md")).unwrap(), b"kept");
    assert!(
        !entry.join("payload").exists(),
        "the payload outlived its restore"
    );
}

/// A restore by copy that meets an entry it cannot make again, a FIFO,
/// answers the error and keeps the trash entry whole and listed. What it
/// made before it stopped stays at the path, so the next restore finds the
/// path taken; with that moved away, the entry restores whole by a rename.
#[cfg(unix)]
#[test]
fn a_restore_by_copy_that_meets_a_fifo_keeps_the_entry_whole() {
    use std::os::unix::fs::FileTypeExt as _;
    let f = Fixture::plain();
    f.write("dir/notes/a.md", "alpha");
    let fifo = std::ffi::CString::new(
        f.abs("dir/notes/pipe")
            .into_os_string()
            .into_encoded_bytes(),
    )
    .unwrap();
    // SAFETY: `fifo` is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
    let (reservation, plan) = f.reserve_and_plan("dir/notes");
    let issued = f.ws().remove_planned(&plan, reservation).unwrap();
    let id = issued.trash_id().to_string();
    let payload = f.trash().join(&id).join("payload");
    let held = files_below(&payload);
    assert_eq!(held.len(), 2);

    let forced = trash::restore_copies::force(&f.trash());
    let refused = f.ws().trash_restore(&id);
    assert!(matches!(refused, Err(ChanError::Io(_))), "{refused:?}");
    assert_eq!(files_below(&payload), held, "the payload lost an entry");
    assert_eq!(f.listed(&id).original_path, "dir/notes");
    assert!(f.abs("dir/notes").is_dir());
    let again = f.ws().trash_restore(&id);
    assert!(
        matches!(again, Err(ChanError::TrashOccupied(_))),
        "{again:?}"
    );
    drop(forced);

    std::fs::remove_dir_all(f.abs("dir/notes")).unwrap();
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/notes/a.md")).unwrap(), b"alpha");
    assert!(std::fs::symlink_metadata(f.abs("dir/notes/pipe"))
        .unwrap()
        .file_type()
        .is_fifo());
}

/// A process that dies between a file's move aside and its unlink leaves
/// the file under the removal's private name, which the replay finds by the
/// manifest and judges as it judges any original: the file the copy was
/// made of is unlinked, alone in its folder or a folder's child, and the
/// delete ends complete; another program's file is given the name back and
/// ends visible. Nothing stays under a private name.
#[test]
fn an_entry_a_dead_removal_left_aside_is_settled_at_the_next_open() {
    let aside_of = |id: &str| format!("{}{id}.aside-", trash::TOMBSTONE_PREFIX);
    let killed = |f: &Fixture, issued: &mut RemovalIssued| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f.remove_all(issued, 1);
        }))
        .is_err()
    };

    // A file removed alone.
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/a.md");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 1, "{check:?}");
    let _kill = seams::at(&under_hidden("dir", &id, ""), seams::Point::Aside, |_| {
        panic!("killed between the move aside and the unlink")
    });
    assert!(killed(&f, &mut issued), "the removal ran past its kill");
    assert_eq!(names_in(&f.abs("dir")), [format!("{}0", aside_of(&id))]);
    drop(issued);
    let f = f.reopen();
    assert!(names_in(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");

    // A file of a folder.
    let f = Fixture::new();
    let before = f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 7, "{check:?}");
    let _kill = seams::at(
        &under_hidden("dir", &id, "sub/b.md"),
        seams::Point::Aside,
        |_| panic!("killed between the move aside and the unlink"),
    );
    assert!(killed(&f, &mut issued), "the removal ran past its kill");
    let left = names_in(&f.tombstone("dir", &id).join("sub"));
    assert!(
        matches!(left.as_slice(), [name] if name.starts_with(&aside_of(&id))),
        "{left:?}"
    );
    drop(issued);
    let f = f.reopen();
    assert!(names_in(&f.abs("dir")).is_empty());
    assert!(intents(&f.trash()).is_empty());
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(files_below(&f.abs("dir/notes")), before);

    // Another program's file, renamed onto the name after the removal's
    // look, taken aside in the file's place.
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/b.md", "bravo");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 3, "{check:?}");
    let key = under_hidden("dir", &id, "a.md");
    let _swap = seams::at(&key, seams::Point::Unlinking, {
        let hidden = f.tombstone("dir", &id);
        move |_| {
            std::fs::write(hidden.join("other"), "another program's").unwrap();
            std::fs::rename(hidden.join("other"), hidden.join("a.md")).unwrap();
        }
    });
    let _kill = seams::at(&key, seams::Point::Aside, |_| {
        panic!("killed between the move aside and the unlink")
    });
    assert!(killed(&f, &mut issued), "the removal ran past its kill");
    drop(issued);
    let f = f.reopen();
    assert_eq!(names_in(&f.abs("dir")), ["notes copy"]);
    assert_eq!(
        files_below(&f.abs("dir/notes copy")),
        BTreeMap::from([("a.md".to_string(), b"another program's".to_vec())])
    );
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(
        std::fs::read(f.trash().join(&id).join("payload/a.md")).unwrap(),
        b"alpha"
    );

    // A symlink of a folder.
    #[cfg(unix)]
    {
        let f = Fixture::new();
        f.write("dir/notes/x", "ordinary file");
        std::os::unix::fs::symlink("x", f.abs("dir/notes/link")).unwrap();
        let (mut issued, id) = f.publish("dir/notes");
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(check.verified, 3, "{check:?}");
        let _kill = seams::at(
            &under_hidden("dir", &id, "link"),
            seams::Point::Aside,
            |_| panic!("killed between the move aside and the unlink"),
        );
        assert!(killed(&f, &mut issued), "the removal ran past its kill");
        drop(issued);
        let f = f.reopen();
        assert!(names_in(&f.abs("dir")).is_empty());
        assert!(intents(&f.trash()).is_empty());
        f.ws().trash_restore(&id).unwrap();
        assert_eq!(
            std::fs::read_link(f.abs("dir/notes/link"))
                .unwrap()
                .into_os_string(),
            "x"
        );
    }
}

/// A file removed alone that a dead removal left under its private name,
/// replayed with a `staged.json` that does not read: nothing says what the
/// name holds, so it is made visible beside the source's name, never under
/// it, and the copy stays restorable.
#[test]
fn the_replay_with_an_unreadable_manifest_makes_a_file_left_aside_visible() {
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/a.md");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 1, "{check:?}");
    let _kill = seams::at(&under_hidden("dir", &id, ""), seams::Point::Aside, |_| {
        panic!("killed between the move aside and the unlink")
    });
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.remove_all(&mut issued, 1);
    }));
    assert!(killed.is_err(), "the removal ran past its kill");
    drop(issued);
    std::fs::write(f.trash().join(&id).join(trash::STAGED_FILE), "{not json").unwrap();

    let f = f.reopen();
    assert_eq!(names_in(&f.abs("dir")), ["a copy.md"]);
    assert_eq!(std::fs::read(f.abs("dir/a copy.md")).unwrap(), b"alpha");
    assert!(intents(&f.trash()).is_empty());
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
}

/// What another program puts at a verified link's name between the
/// removal's look and its unlink in
/// [`a_link_is_unlinked_only_while_it_is_the_link_looked_at`].
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum OntoLink {
    File,
    LinkElsewhere,
    LinkToTheSame,
}

/// A symlink is removed as a file is: looked at, taken to its private name
/// and unlinked there only while it is that same symlink with that target.
/// A file, a link to another target, or another link to the same target
/// renamed onto its name after the look goes back to the name and is left;
/// and a link whose target changed since its check fails the look, so it is
/// never taken aside.
#[cfg(unix)]
#[test]
fn a_link_is_unlinked_only_while_it_is_the_link_looked_at() {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicBool;
    let linked = |f: &Fixture| {
        f.write("dir/notes/x", "ordinary file");
        symlink("x", f.abs("dir/notes/link")).unwrap();
        let (mut issued, id) = f.publish("dir/notes");
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(check.verified, 3, "{check:?}");
        (issued, id)
    };
    for onto in [
        OntoLink::File,
        OntoLink::LinkElsewhere,
        OntoLink::LinkToTheSame,
    ] {
        let f = Fixture::new();
        let (mut issued, id) = linked(&f);
        let hidden = f.tombstone("dir", &id);
        let _seam = seams::at(
            &under_hidden("dir", &id, "link"),
            seams::Point::Unlinking,
            {
                let hidden = hidden.clone();
                move |_| {
                    let other = hidden.join("other");
                    match onto {
                        OntoLink::File => std::fs::write(&other, "a file"),
                        OntoLink::LinkElsewhere => symlink("y", &other),
                        OntoLink::LinkToTheSame => symlink("x", &other),
                    }
                    .unwrap();
                    std::fs::rename(&other, hidden.join("link")).unwrap();
                }
            },
        );
        f.remove_all(&mut issued, usize::MAX);
        assert_eq!(names_in(&hidden), ["link"], "{onto:?}");
        let link = hidden.join("link");
        match onto {
            OntoLink::File => assert_eq!(std::fs::read(&link).unwrap(), b"a file"),
            OntoLink::LinkElsewhere => {
                assert_eq!(std::fs::read_link(&link).unwrap().into_os_string(), "y");
            }
            OntoLink::LinkToTheSame => {
                assert_eq!(std::fs::read_link(&link).unwrap().into_os_string(), "x");
            }
        }
        assert_eq!(
            f.ws().release_leftovers(issued).unwrap(),
            RemovalRelease::KeptAs("dir/notes copy".into()),
            "{onto:?}"
        );
    }

    let f = Fixture::new();
    let (mut issued, id) = linked(&f);
    let link = f.tombstone("dir", &id).join("link");
    std::fs::remove_file(&link).unwrap();
    symlink("y", &link).unwrap();
    let taken = Arc::new(AtomicBool::new(false));
    let _seam = seams::at(
        &under_hidden("dir", &id, "link"),
        seams::Point::Unlinking,
        {
            let taken = Arc::clone(&taken);
            move |_| taken.store(true, Ordering::SeqCst)
        },
    );
    f.remove_all(&mut issued, usize::MAX);
    assert!(
        !taken.load(Ordering::SeqCst),
        "a link that failed its look was taken aside"
    );
    assert_eq!(std::fs::read_link(&link).unwrap().into_os_string(), "y");
}

/// A verified file written between the removal's look at its name and its
/// unlink is the same file with another length: under its private name it
/// is not the file looked at, so it goes back to its name and is left.
#[test]
fn a_file_written_between_its_look_and_its_unlink_is_put_back() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 2, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    let _seam = seams::at(
        &under_hidden("dir", &id, "a.md"),
        seams::Point::Unlinking,
        {
            let file = hidden.join("a.md");
            move |_| append(&file, ", written")
        },
    );
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(names_in(&hidden), ["a.md"]);
    assert_eq!(
        std::fs::read(hidden.join("a.md")).unwrap(),
        b"alpha, written"
    );
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
}

/// A file that grows while it is staged is copied to the length its handle
/// had before its first byte, and marked drifted: what it gained is not
/// read.
#[test]
fn a_file_that_grows_while_it_is_staged_is_copied_to_the_length_it_had() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let source = f.abs("dir/notes/a.md");
    let _seam = seams::at(&source, seams::Point::Reading, {
        let source = source.clone();
        move |_| append(&source, ", and more, written while it is read")
    });
    let (_plan, staged) = f.stage("dir/notes");
    let id = staged.trash_id().to_string();
    assert_eq!(staged.size(), 5);
    assert_eq!(
        std::fs::read(f.staging().join(&id).join("payload/a.md")).unwrap(),
        b"alpha"
    );
    let json = staged_json(&f.trash().join(&id));
    let drifted: Vec<&str> = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["drifted"] == true)
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(drifted, ["a.md"]);
    f.ws().discard_staged(staged).unwrap();
}

/// A cancel that comes while a staged file is read back cancels the stage,
/// which leaves no stage and no entry, with the source as it was.
#[test]
fn a_cancel_while_a_copy_is_read_back_cancels_the_stage() {
    use std::sync::atomic::AtomicBool;
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let cancel = Arc::new(AtomicBool::new(false));
    let _seam = seams::at(&f.abs("dir/a.md"), seams::Point::Readback, {
        let cancel = Arc::clone(&cancel);
        move |_| cancel.store(true, Ordering::SeqCst)
    });
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    let id = reservation.id().to_string();
    let staged = f
        .ws()
        .stage_removal(&plan, reservation, &|| cancel.load(Ordering::SeqCst));
    assert!(
        matches!(staged, Err(ChanError::Cancelled)),
        "the read back ran to its end: {staged:?}"
    );
    assert!(!f.staging().join(&id).exists());
    assert!(entry_dirs(&f.trash()).is_empty());
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
}

/// A cancel that comes in the check after a copy again took its copy's
/// place answers `Cancelled`, not a file that differs: the next check
/// verifies the file against its copy again, and the removal completes.
#[test]
fn a_cancel_in_the_check_after_a_copy_again_is_a_cancel_not_a_difference() {
    use std::sync::atomic::AtomicBool;
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let original = f.tombstone("dir", &id).join("a.md");
    std::fs::write(&original, "alpha, written").unwrap();
    backdate(&original);
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.drifted, 1, "{check:?}");

    let cancel = Arc::new(AtomicBool::new(false));
    let _seam = seams::at(&under_hidden("dir", &id, "a.md"), seams::Point::Hashed, {
        let cancel = Arc::clone(&cancel);
        move |_| cancel.store(true, Ordering::SeqCst)
    });
    let cancelled = f
        .ws()
        .recopy_drifted(&mut issued, &|| cancel.load(Ordering::SeqCst));
    assert!(
        matches!(cancelled, Err(ChanError::Cancelled)),
        "{cancelled:?}"
    );
    assert_eq!(
        std::fs::read(f.trash().join(&id).join("payload/a.md")).unwrap(),
        b"alpha, written"
    );
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        (check.verified, check.drifted, check.uncertain),
        (2, 0, 0),
        "{check:?}"
    );
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
}

/// A check only reads the original. A file an interrupted removal left
/// under its private name stays there through the check, which proves it
/// there, counts its entry as one still to settle and its name as no extra
/// entry; the next removal settles it by its unlink, for one operation.
#[test]
fn a_check_leaves_a_file_under_its_private_name_for_the_next_removal() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    f.write("dir/notes/b.md", "bravo");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 3, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    let _kill = seams::at(
        &under_hidden("dir", &id, "a.md"),
        seams::Point::Aside,
        |_| panic!("interrupted between the move aside and the unlink"),
    );
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().remove_verified(&mut issued, 1).is_ok()
    }));
    assert!(interrupted.is_err(), "the batch ran to its end");
    let aside = format!("{}{id}.aside-1", trash::TOMBSTONE_PREFIX);
    let left = [aside.as_str(), "b.md"];
    assert_eq!(names_in(&hidden), left);

    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(names_in(&hidden), left, "the check wrote in the original");
    assert_eq!(
        check,
        RemovalCheck {
            verified: 3,
            drifted: 0,
            uncertain: 0,
            extra: 0
        }
    );
    assert_eq!(
        f.ws().remove_verified(&mut issued, 1).unwrap(),
        RemovalProgress {
            removed: 1,
            remaining: 2
        }
    );
    assert_eq!(names_in(&hidden), ["b.md"]);
    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::Complete
    );
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/notes/a.md")).unwrap(), b"alpha");
}

/// An entry the check proved under its private name is unlinked by the
/// next removal only while it is still what the check saw there: a file
/// written since, or another link to the same target put there since, is
/// given the entry's name back and left.
#[test]
fn an_entry_proven_aside_and_changed_since_is_given_its_name_back() {
    let killed_at_aside = |f: &Fixture, leaf: &str| {
        let (mut issued, id) = f.publish("dir/notes");
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(check.verified, 2, "{check:?}");
        let _kill = seams::at(&under_hidden("dir", &id, leaf), seams::Point::Aside, |_| {
            panic!("interrupted between the move aside and the unlink")
        });
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f.ws().remove_verified(&mut issued, 1).is_ok()
        }));
        assert!(interrupted.is_err(), "the batch ran to its end");
        f.ws().verify_removal(&mut issued, &|| false).unwrap();
        let hidden = f.tombstone("dir", &id);
        let aside = hidden.join(format!("{}{id}.aside-1", trash::TOMBSTONE_PREFIX));
        (issued, hidden, aside)
    };

    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, hidden, aside) = killed_at_aside(&f, "a.md");
    append(&aside, ", written");
    assert_eq!(
        f.ws().remove_verified(&mut issued, 1).unwrap(),
        RemovalProgress {
            removed: 0,
            remaining: 1
        }
    );
    assert_eq!(names_in(&hidden), ["a.md"]);
    assert_eq!(
        std::fs::read(hidden.join("a.md")).unwrap(),
        b"alpha, written"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        std::fs::create_dir_all(f.abs("dir/notes")).unwrap();
        symlink("x", f.abs("dir/notes/link")).unwrap();
        let (mut issued, hidden, aside) = killed_at_aside(&f, "link");
        symlink("x", hidden.join("other")).unwrap();
        std::fs::rename(hidden.join("other"), &aside).unwrap();
        assert_eq!(
            f.ws().remove_verified(&mut issued, 1).unwrap(),
            RemovalProgress {
                removed: 0,
                remaining: 1
            }
        );
        assert_eq!(names_in(&hidden), ["link"]);
    }
}

/// Remove `dir/notes/a.md`, verified, on a filesystem without a no-replace
/// rename, with the file written between the removal's look and its move
/// aside and the link that gives it its name back refused: the batch fails with the file left
/// under its private name. Answers the removal and its trash id.
#[cfg(unix)]
fn failed_with_a_file_left_aside(f: &Fixture) -> (RemovalIssued, String) {
    use crate::no_replace::hooks::{self, Arm, Point};
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 2, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    let _written = seams::at(
        &under_hidden("dir", &id, "a.md"),
        seams::Point::Unlinking,
        {
            let file = hidden.join("a.md");
            move |_| append(&file, ", written")
        },
    );
    let arm = hooks::force(Arm::Link);
    hooks::at(Point::Link, || {
        Err(std::io::Error::other("the name cannot be taken back"))
    });
    let failed = f.ws().remove_verified(&mut issued, 1);
    drop(arm);
    assert!(matches!(failed, Err(ChanError::Io(_))), "{failed:?}");
    assert_eq!(
        names_in(&hidden),
        [format!("{}{id}.aside-1", trash::TOMBSTONE_PREFIX)]
    );
    (issued, id)
}

/// A file a failed batch left under its private name, which is not the file
/// verified any more: the check leaves it there and writes nothing, and the
/// next removal gives it its name back, for one operation, where the check
/// after that finds it drifted.
#[cfg(unix)]
#[test]
fn a_file_a_failed_batch_left_aside_is_given_its_name_back_by_the_next_removal() {
    let f = Fixture::new();
    let (mut issued, id) = failed_with_a_file_left_aside(&f);
    let hidden = f.tombstone("dir", &id);
    let left = names_in(&hidden);

    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(names_in(&hidden), left, "the check wrote in the original");
    assert_eq!(
        check,
        RemovalCheck {
            verified: 2,
            drifted: 0,
            uncertain: 0,
            extra: 0
        }
    );
    assert_eq!(
        f.ws().remove_verified(&mut issued, 1).unwrap(),
        RemovalProgress {
            removed: 0,
            remaining: 1
        }
    );
    assert_eq!(names_in(&hidden), ["a.md"]);
    assert_eq!(
        std::fs::read(hidden.join("a.md")).unwrap(),
        b"alpha, written"
    );
    backdate(&hidden.join("a.md"));
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.drifted), (1, 1), "{check:?}");
}

/// A release settles what waits under a private name before it answers, as
/// a removal would, so nothing kept keeps such a name: a file a failed
/// batch left there, which no check has seen since, goes back to its name
/// in what is kept.
#[cfg(unix)]
#[test]
fn a_release_gives_a_file_a_failed_batch_left_aside_its_name_back() {
    let f = Fixture::new();
    let (issued, _id) = failed_with_a_file_left_aside(&f);
    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(
        files_below(&f.abs("dir/notes copy")),
        BTreeMap::from([("a.md".to_string(), b"alpha, written".to_vec())])
    );
}

/// A release never answers complete while the file removed alone waits
/// under its private name beside the hidden one. One no check has seen
/// there is made visible beside the source's name; one the last check
/// proved to be the file copied is unlinked, and the removal is complete.
#[test]
fn a_release_settles_a_file_removed_alone_that_waits_under_its_private_name() {
    for checked in [false, true] {
        let f = Fixture::new();
        f.write("dir/a.md", "alpha");
        let (mut issued, id) = f.publish("dir/a.md");
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(check.verified, 1, "{check:?}");
        let _kill = seams::at(&under_hidden("dir", &id, ""), seams::Point::Aside, |_| {
            panic!("interrupted between the move aside and the unlink")
        });
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f.ws().remove_verified(&mut issued, 1).is_ok()
        }));
        assert!(interrupted.is_err(), "the batch ran to its end");
        let left = [format!("{}{id}.aside-0", trash::TOMBSTONE_PREFIX)];
        assert_eq!(names_in(&f.abs("dir")), left);

        if checked {
            f.ws().verify_removal(&mut issued, &|| false).unwrap();
            assert_eq!(names_in(&f.abs("dir")), left, "the check wrote beside it");
        }
        let release = f.ws().release_leftovers(issued).unwrap();
        if checked {
            assert_eq!(release, RemovalRelease::Complete);
            assert!(names_in(&f.abs("dir")).is_empty());
        } else {
            assert_eq!(release, RemovalRelease::KeptAs("dir/a copy.md".into()));
            assert_eq!(names_in(&f.abs("dir")), ["a copy.md"]);
            assert_eq!(std::fs::read(f.abs("dir/a copy.md")).unwrap(), b"alpha");
        }
        assert!(intents(&f.trash()).is_empty(), "checked {checked}");
        f.ws().trash_restore(&id).unwrap();
        assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    }
}

/// Another file renamed onto a copied file's name between the check's look
/// at the name and its open there is not the file copied: the handle
/// decides, the file is uncertain, never drifted, and no copy again puts its
/// bytes over the copy.
#[test]
fn another_file_opened_at_a_looked_at_name_is_uncertain_not_drifted() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let hidden = f.tombstone("dir", &id);
    let _seam = seams::at(&under_hidden("dir", &id, "a.md"), seams::Point::Looked, {
        let hidden = hidden.clone();
        move |_| {
            std::fs::write(hidden.join("other"), "another program's").unwrap();
            backdate(&hidden.join("other"));
            std::fs::rename(hidden.join("other"), hidden.join("a.md")).unwrap();
        }
    });
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(
        (check.verified, check.drifted, check.uncertain),
        (1, 0, 1),
        "{check:?}"
    );
    let check = f.ws().recopy_drifted(&mut issued, &|| false).unwrap();
    assert_eq!(check.uncertain, 1, "{check:?}");
    assert_eq!(
        std::fs::read(f.trash().join(&id).join("payload/a.md")).unwrap(),
        b"alpha"
    );
}

/// A private name already taken, by what an earlier removal left there or
/// by anything else, refuses the move aside: the entry stays at its name,
/// the batch goes on, and the next check counts what has the private name
/// as an entry to settle, which the next removal gives a name beside the
/// entry's, the entry's own being taken.
#[test]
fn a_private_name_already_taken_keeps_the_entry_at_its_name() {
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 2, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    let aside = format!("{}{id}.aside-1", trash::TOMBSTONE_PREFIX);
    std::fs::write(hidden.join(&aside), "left there").unwrap();

    f.remove_all(&mut issued, usize::MAX);
    assert_eq!(names_in(&hidden), [aside.as_str(), "a.md"]);
    assert_eq!(std::fs::read(hidden.join("a.md")).unwrap(), b"alpha");

    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.extra), (2, 0), "{check:?}");
    assert_eq!(
        f.ws().remove_verified(&mut issued, 1).unwrap(),
        RemovalProgress {
            removed: 0,
            remaining: 1
        }
    );
    assert_eq!(names_in(&hidden), ["a copy.md", "a.md"]);
    assert_eq!(
        std::fs::read(hidden.join("a copy.md")).unwrap(),
        b"left there"
    );
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!((check.verified, check.extra), (2, 1), "{check:?}");
}

/// A file's way back from its entry to its name, on a filesystem without a
/// no-replace rename, killed between its link and its unlink: the file is at
/// its name and still the entry's payload, under no private name. The next
/// open finds the payload to be a second name of the file at its name,
/// removes it, and discards the entry: the delete was refused, and the file
/// is where the refusal put it.
#[cfg(unix)]
#[test]
fn a_move_back_killed_between_its_link_and_its_unlink_is_finished_at_the_next_open() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::plain();
    f.write("dir/a.md", "alpha");
    let (reservation, plan) = f.reserve_and_plan("dir/a.md");
    let id = reservation.id().to_string();
    let entry = f.trash().join(&id);
    trash::inject_test_meta_write_failure(&f.trash(), None);
    let arm = hooks::force(Arm::Link);
    hooks::at(Point::MoveLinked, || {
        panic!("killed with the file under both names")
    });
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().remove_planned(&plan, reservation).is_ok()
    }));
    drop(arm);
    assert!(killed.is_err(), "the move back ran to its end");
    assert_eq!(std::fs::read(entry.join("payload")).unwrap(), b"alpha");
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");

    let f = f.reopen();
    assert_eq!(names_in(&f.abs("dir")), ["a.md"]);
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(!entry.exists(), "{:?}", names_in(&entry));
    assert!(f.ws().trash_list().unwrap().is_empty());
}

/// A release killed between the link that gives a lone file's remainder its
/// visible name and the removal of its hidden name leaves both names and
/// the intent; the next open finds the visible name to be the very file,
/// removes the hidden name, and makes no third name.
#[cfg(unix)]
#[test]
fn a_release_killed_between_its_link_and_its_unlink_is_finished_at_the_next_open() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::new();
    f.write("dir/a.md", "copied");
    let (issued, id) = f.publish("dir/a.md");
    let hidden = f.tombstone("dir", &id);
    std::fs::write(&hidden, "newer bytes").unwrap();
    backdate(&hidden);
    let arm = hooks::force(Arm::Link);
    hooks::at(Point::MoveLinked, || {
        panic!("killed with the remainder under both names")
    });
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().release_leftovers(issued).is_ok()
    }));
    drop(arm);
    assert!(killed.is_err(), "the release ran to its end");
    assert_eq!(names_in(&f.abs("dir")).len(), 2);
    assert_eq!(intents(&f.trash()).len(), 1);

    let f = f.reopen();
    assert_eq!(names_in(&f.abs("dir")), ["a copy.md"]);
    assert_eq!(
        std::fs::read(f.abs("dir/a copy.md")).unwrap(),
        b"newer bytes"
    );
    assert!(intents(&f.trash()).is_empty());
    f.ws().trash_restore(&id).unwrap();
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"copied");
}

/// A delete killed with its file under the hidden name, whose put back at
/// the next replay is killed again between its link and its unlink: both
/// names hold the file and the intent is kept, and the open after that
/// removes the hidden name and discards the entry and its stage.
#[cfg(unix)]
#[test]
fn a_put_back_killed_between_its_link_and_its_unlink_is_finished_by_the_next_replay() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (plan, staged) = f.stage("dir/a.md");
    let id = staged.trash_id().to_string();
    let _kill = removal_hooks::at(&f.abs("dir/a.md"), Step::Tombstoned, || {
        panic!("killed at the hidden name")
    });
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.ws().remove_staged(&plan, staged).is_ok()
    }));
    assert!(killed.is_err(), "the removal ran past its kill");

    let arm = hooks::force(Arm::Link);
    hooks::at(Point::MoveLinked, || {
        panic!("killed with the file under both names")
    });
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        trash::replay_intents(&f.trash(), &f.staging(), &f.workspace.fs).len()
    }));
    drop(arm);
    assert!(killed.is_err(), "the put back ran to its end");
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert_eq!(hidden_names(&f.abs("dir")).len(), 1);
    assert_eq!(intents(&f.trash()).len(), 1);

    let f = f.reopen();
    assert_eq!(names_in(&f.abs("dir")), ["a.md"]);
    assert_eq!(std::fs::read(f.abs("dir/a.md")).unwrap(), b"alpha");
    assert!(entry_dirs(&f.trash()).is_empty());
    assert!(!f.staging().join(&id).exists());
}

/// On a filesystem without a no-replace rename a symlink goes back to its
/// name by a link of the symlink itself, and where nothing links at all, by
/// a look and a plain rename, so it is never kept under its private name
/// for want of a way back.
#[cfg(unix)]
#[test]
fn a_symlink_goes_back_by_its_own_link_or_by_a_plain_rename() {
    use crate::no_replace::hooks::{self, Arm};
    use std::os::unix::fs::symlink;
    for arm in [Arm::Link, Arm::Copy] {
        let f = Fixture::new();
        f.write("dir/notes/x", "ordinary file");
        symlink("x", f.abs("dir/notes/link")).unwrap();
        let (mut issued, id) = f.publish("dir/notes");
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(check.verified, 3, "{check:?}");
        let hidden = f.tombstone("dir", &id);
        let _swap = seams::at(
            &under_hidden("dir", &id, "link"),
            seams::Point::Unlinking,
            {
                let hidden = hidden.clone();
                move |_| {
                    symlink("y", hidden.join("other")).unwrap();
                    std::fs::rename(hidden.join("other"), hidden.join("link")).unwrap();
                }
            },
        );
        let forced = hooks::force(arm);
        let batch = f.ws().remove_verified(&mut issued, 2);
        drop(forced);
        assert_eq!(batch.map(|batch| batch.removed).ok(), Some(0), "{arm:?}");
        assert_eq!(names_in(&hidden), ["link", "x"], "{arm:?}");
        assert_eq!(
            std::fs::read_link(hidden.join("link"))
                .unwrap()
                .into_os_string(),
            "y",
            "{arm:?}"
        );
    }
}

/// A replay that cannot give an entry left under its private name its name
/// back ends there, with the intent kept and the original still hidden,
/// rather than make the rest visible with that entry hidden inside it; the
/// next open settles it.
#[cfg(unix)]
#[test]
fn a_replay_that_cannot_settle_an_entry_left_aside_keeps_the_intent() {
    use crate::no_replace::hooks::{self, Arm, Point};
    let f = Fixture::new();
    let (issued, _id) = failed_with_a_file_left_aside(&f);
    drop(issued);
    let arm = hooks::force(Arm::Link);
    hooks::at(Point::Link, || {
        Err(std::io::Error::other("the name cannot be taken back"))
    });
    trash::replay_intents(&f.trash(), &f.staging(), &f.workspace.fs);
    drop(arm);
    assert_eq!(intents(&f.trash()).len(), 1, "the replay ended the delete");
    assert_eq!(hidden_names(&f.abs("dir")).len(), 1);

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(names_in(&f.abs("dir")), ["notes copy"]);
    assert_eq!(
        files_below(&f.abs("dir/notes copy")),
        BTreeMap::from([("a.md".to_string(), b"alpha, written".to_vec())])
    );
}

/// An unlink refused once the file is under its private name leaves it
/// there, recorded: the release that follows gives it its name back before
/// it makes the rest visible, so no file stays hidden with no intent left to
/// name it.
#[cfg(unix)]
#[test]
fn a_file_whose_unlink_is_refused_under_its_private_name_is_settled_by_the_release() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 7, "{check:?}");
    let sub = f.tombstone("dir", &id).join("sub");
    let _refuse = seams::at(
        &under_hidden("dir", &id, "sub/b.md"),
        seams::Point::Aside,
        {
            let sub = sub.clone();
            move |_| set_mode(&sub, 0o555)
        },
    );
    let batch = f.ws().remove_verified(&mut issued, usize::MAX);
    set_mode(&sub, 0o755);
    assert!(batch.is_err(), "the unlink was not refused: {batch:?}");
    let left = names_in(&sub);
    assert!(
        matches!(left.as_slice(), [name] if name.contains(".aside-")),
        "{left:?}"
    );

    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/notes copy".into())
    );
    assert_eq!(names_in(&f.abs("dir/notes copy/sub")), ["b.md"]);
    assert_eq!(
        std::fs::read(f.abs("dir/notes copy/sub/b.md")).unwrap(),
        b"bravo!"
    );
    assert!(intents(&f.trash()).is_empty());
}

/// A file removed alone that is not the file verified goes back from its
/// private name to the hidden name, which only the removal owns. Where
/// another entry has taken the hidden name meanwhile, it goes beside the
/// source's name, visible, never beside the hidden name, where nothing
/// would look for it.
#[test]
fn a_lone_file_whose_hidden_name_is_taken_goes_back_beside_its_source() {
    let f = Fixture::new();
    f.write("dir/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/a.md");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 1, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    let key = under_hidden("dir", &id, "");
    let _written = seams::at(&key, seams::Point::Unlinking, {
        let hidden = hidden.clone();
        move |_| append(&hidden, ", written")
    });
    let _taken = seams::at(&key, seams::Point::Aside, {
        let hidden = hidden.clone();
        move |_| std::fs::write(&hidden, "another program's").unwrap()
    });
    assert_eq!(f.ws().remove_verified(&mut issued, 1).unwrap().removed, 0);
    let tombstone = format!("{}{id}", trash::TOMBSTONE_PREFIX);
    assert_eq!(names_in(&f.abs("dir")), [tombstone.as_str(), "a copy.md"]);
    assert_eq!(
        std::fs::read(f.abs("dir/a copy.md")).unwrap(),
        b"alpha, written"
    );

    assert_eq!(
        f.ws().release_leftovers(issued).unwrap(),
        RemovalRelease::KeptAs("dir/a copy 2.md".into())
    );
    assert_eq!(names_in(&f.abs("dir")), ["a copy 2.md", "a copy.md"]);
    assert_eq!(
        std::fs::read(f.abs("dir/a copy 2.md")).unwrap(),
        b"another program's"
    );
}

/// A file on a filesystem with neither a no-replace rename nor hard links
/// goes back to its name by a look that finds the name free and a plain
/// rename.
#[cfg(unix)]
#[test]
fn a_file_goes_back_by_a_plain_rename_where_nothing_links() {
    use crate::no_replace::hooks::{self, Arm};
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 2, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    let _written = seams::at(
        &under_hidden("dir", &id, "a.md"),
        seams::Point::Unlinking,
        {
            let file = hidden.join("a.md");
            move |_| append(&file, ", written")
        },
    );
    let arm = hooks::force(Arm::Copy);
    let batch = f.ws().remove_verified(&mut issued, 2).unwrap();
    drop(arm);
    assert_eq!(batch.removed, 0);
    assert_eq!(names_in(&hidden), ["a.md"]);
    assert_eq!(
        std::fs::read(hidden.join("a.md")).unwrap(),
        b"alpha, written"
    );
}

/// The move aside refuses a private name that is taken on a filesystem
/// without a no-replace rename as well, where it is a look and a plain
/// rename: what an earlier removal left under the name is not replaced.
#[cfg(unix)]
#[test]
fn a_private_name_taken_is_not_replaced_on_the_fallback() {
    use crate::no_replace::hooks::{self, Arm};
    let f = Fixture::new();
    f.write("dir/notes/a.md", "alpha");
    let (mut issued, id) = f.publish("dir/notes");
    let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
    assert_eq!(check.verified, 2, "{check:?}");
    let hidden = f.tombstone("dir", &id);
    let aside = format!("{}{id}.aside-1", trash::TOMBSTONE_PREFIX);
    std::fs::write(hidden.join(&aside), "left there").unwrap();
    let arm = hooks::force(Arm::Link);
    f.remove_all(&mut issued, usize::MAX);
    drop(arm);
    assert_eq!(names_in(&hidden), [aside.as_str(), "a.md"]);
    assert_eq!(std::fs::read(hidden.join(&aside)).unwrap(), b"left there");
    assert_eq!(std::fs::read(hidden.join("a.md")).unwrap(), b"alpha");
}

/// The judge of a file under its private name reads each of its marks on
/// its own: a file rewritten in place to the same length, which moves its
/// modification time alone, and one grown with its modification time set
/// back, which moves its length alone, both go back to their name.
#[test]
fn the_judge_after_the_move_aside_reads_each_mark() {
    for same_length in [true, false] {
        let f = Fixture::new();
        f.write("dir/notes/a.md", "alpha");
        let (mut issued, id) = f.publish("dir/notes");
        let check = f.ws().verify_removal(&mut issued, &|| false).unwrap();
        assert_eq!(check.verified, 2, "{check:?}");
        let hidden = f.tombstone("dir", &id);
        let file = hidden.join("a.md");
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        let _seam = seams::at(
            &under_hidden("dir", &id, "a.md"),
            seams::Point::Unlinking,
            {
                let file = file.clone();
                move |_| {
                    if same_length {
                        std::fs::write(&file, "ALPHA").unwrap();
                    } else {
                        append(&file, ", more");
                        set_modified(&file, mtime);
                    }
                }
            },
        );
        f.remove_all(&mut issued, usize::MAX);
        let want: &[u8] = if same_length {
            b"ALPHA"
        } else {
            b"alpha, more"
        };
        assert_eq!(names_in(&hidden), ["a.md"], "same length {same_length}");
        assert_eq!(
            std::fs::read(&file).unwrap(),
            want,
            "same length {same_length}"
        );
        assert_eq!(
            f.ws().release_leftovers(issued).unwrap(),
            RemovalRelease::KeptAs("dir/notes copy".into())
        );
    }
}

/// A filesystem that takes shorter names than 255 bytes refuses the name
/// beside the source as too long: the same name is tried again, shorter by
/// a step each time, until one fits, at the release and at the replay.
#[test]
fn a_name_refused_as_too_long_is_tried_again_shorter() {
    let leaf = "n".repeat(60);
    let kept = format!("{} copy", "n".repeat(28));
    for replay in [false, true] {
        let f = Fixture::new();
        f.write(&format!("dir/{leaf}/file"), "base");
        let (issued, id) = f.publish(&format!("dir/{leaf}"));
        std::fs::write(f.tombstone("dir", &id).join("late"), "late").unwrap();
        let limit = crate::rooted_fs::name_limits::force(40);
        let f = if replay {
            drop(issued);
            f.reopen()
        } else {
            assert_eq!(
                f.ws().release_leftovers(issued).ok(),
                Some(RemovalRelease::KeptAs(format!("dir/{kept}")))
            );
            f
        };
        drop(limit);
        assert_eq!(
            names_in(&f.abs("dir")),
            std::slice::from_ref(&kept),
            "replay {replay}"
        );
        assert_eq!(
            std::fs::read(f.abs(&format!("dir/{kept}/late"))).unwrap(),
            b"late",
            "replay {replay}"
        );
    }
}

/// The sweep reads an entry it means to reclaim under the lock of entry
/// births, its intent before its `meta.json`: an entry with no `meta.json`
/// whose delete is in flight is that delete's, however far the delete runs
/// on while the sweep reads, to its `meta.json` and the unlinks of its
/// marker and its intent. Read the other way round, the finished entry
/// would be junk: no `meta.json` when that was read, and no intent after.
#[test]
fn a_sweep_that_reads_an_entry_while_its_delete_ends_keeps_the_entry() {
    use crate::trash::{DeleteIntent, IntentMode};
    use std::sync::mpsc;
    let wait = Duration::from_secs(30);
    let f = Fixture::plain();
    let trash_dir = f.trash();
    std::fs::create_dir_all(&trash_dir).unwrap();
    let (events, event) = mpsc::channel();
    let (go, gate) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let births = trash::hold_entry_births(&trash_dir);
        let _listening = trash::birth_waits::listen(&trash_dir, {
            let events = events.clone();
            move || {
                let _ = events.send("waited");
            }
        });
        let (id, entry) = trash::reserve_entry(&trash_dir).unwrap();
        let sweep = scope.spawn({
            let (trash_dir, events) = (trash_dir.clone(), events.clone());
            move || {
                let swept = trash::sweep_expired(&trash_dir, trash::TRASH_RETENTION_SECS);
                let _ = events.send("swept");
                swept
            }
        });
        // The sweep looked without the lock, found no intent, no marker and
        // no meta.json, and waits for the birth.
        assert_eq!(event.recv_timeout(wait).unwrap(), "waited");
        let _pausing = trash::birth_waits::after_look(&trash_dir, {
            let events = events.clone();
            move || {
                let _ = events.send("read no meta.json");
                let _ = gate.recv_timeout(wait);
            }
        });
        let intent = DeleteIntent::new(&id, "a.md", IntentMode::SameDevice);
        trash::write_intent(&entry, &intent).unwrap();
        trash::mark_in_flight(&entry, "a.md").unwrap();
        drop(births);
        // The sweep holds the lock. It has either read no meta.json and
        // stopped there, or found the intent first and passed the entry by.
        let reached = event.recv_timeout(wait).unwrap();
        std::fs::write(entry.join(trash::PAYLOAD), "only copy").unwrap();
        trash::write_meta(&entry, "a.md", 9, false).unwrap();
        trash::clear_marker(&entry).unwrap();
        trash::clear_intent(&entry).unwrap();
        let _ = go.send(());
        sweep.join().unwrap().unwrap();

        assert_eq!(
            std::fs::read(entry.join(trash::PAYLOAD)).ok().as_deref(),
            Some(&b"only copy"[..]),
            "the sweep removed a just published entry as junk (it {reached})"
        );
        assert!(entry.join("meta.json").is_file());
    });
}

/// A replay that cannot read every entry of a payload does not write its
/// size again: the `meta.json` stays as it is and the delete stays in
/// flight, so a size that was right is never replaced by a part of it.
#[cfg(unix)]
#[test]
fn a_replay_that_cannot_measure_the_payload_keeps_its_meta_and_its_intent() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    f.seed_folder("dir/notes");
    let (issued, id) = f.publish("dir/notes");
    drop(issued);
    let entry = f.trash().join(&id);
    let meta = std::fs::read(entry.join("meta.json")).unwrap();
    set_mode(&entry.join("payload/sub"), 0o000);

    let f = f.reopen();
    let unchanged = std::fs::read(entry.join("meta.json")).unwrap() == meta;
    let kept = intents(&f.trash()).len();
    set_mode(&entry.join("payload/sub"), 0o755);
    assert!(
        unchanged,
        "the size was written again from a part of the payload"
    );
    assert_eq!(kept, 1, "the delete ended with its payload unmeasured");

    let f = f.reopen();
    assert!(intents(&f.trash()).is_empty());
    assert_eq!(f.listed(&id).size, 14);
}

/// A published removal dropped before its release has not finished: its
/// original waits under its hidden name in the folder that holds its
/// source. The plans of a move and of a delete of that folder name its
/// source, and so do those of a folder further above the source of another
/// one; a sibling folder, a file and a new folder at the source's name name
/// nothing, and once the replay at the next open has settled both, no plan
/// names anything.
#[test]
fn a_removal_left_unfinished_is_unsettled_for_every_folder_above_its_source() {
    let f = Fixture::new();
    f.seed_folder("p/f");
    f.seed_folder("a/p/f");
    f.write("p/x.md", "x");
    f.write("s/y.md", "y");
    let (issued, _) = f.publish("p/f");
    drop(issued);
    let (issued, _) = f.publish("a/p/f");
    drop(issued);
    f.write("p/f/n.md", "n");
    let looks = |f: &Fixture| {
        let renamed = |from: &str, to: &str| {
            f.ws()
                .plan_rename(from, to, None, &|| false)
                .unwrap()
                .unsettled()
                .to_vec()
        };
        let removed = |rel: &str| {
            let (reservation, plan) = f.reserve_and_plan(rel);
            f.ws().discard_removal(reservation).unwrap();
            plan.unsettled().to_vec()
        };
        (
            (renamed("p", "q"), removed("p")),
            (renamed("a", "b"), removed("a")),
            (
                renamed("s", "t"),
                renamed("p/x.md", "p/z.md"),
                removed("p/x.md"),
            ),
            (renamed("p/f", "p/g"), removed("p/f")),
        )
    };
    let before = looks(&f);
    let f = f.reopen();
    let after = looks(&f);
    let owned =
        |paths: &[&str]| -> Vec<String> { paths.iter().map(|path| path.to_string()).collect() };
    assert_eq!(
        (before, after),
        (
            (
                (owned(&["p/f"]), owned(&["p/f"])),
                (owned(&["a/p/f"]), owned(&["a/p/f"])),
                (owned(&[]), owned(&[]), owned(&[])),
                (owned(&[]), owned(&[])),
            ),
            (
                (owned(&[]), owned(&[])),
                (owned(&[]), owned(&[])),
                (owned(&[]), owned(&[]), owned(&[])),
                (owned(&[]), owned(&[])),
            ),
        ),
        "(before the next open, after it), each ((the move of p, its delete), (the move of a, \
         its delete), (the move of s, the move of p/x.md, its delete), (the move of the new \
         p/f, its delete))"
    );
}

/// A reservation whose delete has moved nothing, its intent alone in its
/// entry, holds no folder back: the plans of a move and of a delete of the
/// folder that holds its source name nothing.
#[test]
fn a_bare_reservation_is_unsettled_for_no_folder() {
    let f = Fixture::new();
    f.write("p/x/a.md", "a");
    let reservation = f.ws().reserve_removal("p/x").unwrap();
    let renamed = f
        .ws()
        .plan_rename("p", "q", None, &|| false)
        .unwrap()
        .unsettled()
        .to_vec();
    let (other, removed) = f.reserve_and_plan("p");
    f.ws().discard_removal(other).unwrap();
    f.ws().discard_removal(reservation).unwrap();
    assert_eq!(
        (renamed, removed.unsettled().to_vec()),
        (Vec::<String>::new(), Vec::<String>::new()),
        "(the move of p, its delete)"
    );
}
