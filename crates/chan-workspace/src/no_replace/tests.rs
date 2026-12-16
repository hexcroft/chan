//! The tests at the top run the platform's own call and run everywhere. The
//! `unix` module forces the fallback arms and acts as another writer at the
//! operations' hook points.

use super::*;
use std::fs as stdfs;

fn open(tmp: &tempfile::TempDir) -> Dir {
    Dir::open_ambient_dir(tmp.path(), cap_std::ambient_authority()).unwrap()
}

fn read(path: &Path) -> String {
    stdfs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn absent(path: &Path) -> bool {
    matches!(stdfs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// Every entry under `root` at any depth: its root-relative name with `/`
/// separators, its type as the directory lists it (a symlink is not
/// followed), and its path.
fn entries(root: &Path) -> Vec<(String, stdfs::FileType, PathBuf)> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in stdfs::read_dir(&folder).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if kind.is_dir() {
                pending.push(path.clone());
            }
            out.push((rel, kind, path));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The tree under `root` as names and what each holds: a file's text, `/`
/// for a directory, `-> target` for a symlink, `special` for anything else,
/// which is never opened. Equal snapshots are one tree as far as names and
/// bytes go.
fn snapshot(root: &Path) -> Vec<(String, String)> {
    entries(root)
        .into_iter()
        .map(|(rel, kind, path)| {
            let held = if kind.is_dir() {
                "/".to_string()
            } else if kind.is_file() {
                read(&path)
            } else if kind.is_symlink() {
                format!("-> {}", stdfs::read_link(&path).unwrap().display())
            } else {
                "special".to_string()
            };
            (rel, held)
        })
        .collect()
}

/// A tree written out by hand, in `snapshot`'s form.
fn tree(items: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut tree: Vec<_> = items
        .iter()
        .map(|(rel, held)| (rel.to_string(), held.to_string()))
        .collect();
    tree.sort();
    tree
}

/// Fail when anything under `root` still has a name from the namespace the
/// operations reserve for their private names: a finished operation, failed
/// or not, leaves none that it does not hand to its caller.
fn assert_no_reserved(root: &Path) {
    let left: Vec<String> = entries(root)
        .into_iter()
        .map(|(rel, ..)| rel)
        .filter(|rel| {
            rel.rsplit('/')
                .next()
                .is_some_and(|leaf| leaf.starts_with(".chan-write-"))
        })
        .collect();
    assert!(left.is_empty(), "private names left behind: {left:?}");
}

/// [`move_entry`] as a plain I/O result, for checks that hold for both
/// primitives. A refused move must not have taken its source aside.
fn moved(dir: &Dir, from: &Path, to: &Path) -> io::Result<()> {
    move_entry(dir, from, to).map_err(|error| {
        assert!(
            error.detached.is_none(),
            "a refused move left its source aside: {error:?}"
        );
        match error.refusal {
            Refusal::Io(error) => error,
            other => panic!("not an I/O refusal: {other:?}"),
        }
    })
}

fn published(dir: &Dir, stage: &Path, to: &Path) -> io::Result<()> {
    publish(dir, PrivateStage::claimed(stage), to)
}

/// Ask `give` to give a file and a directory each name that is already
/// held: by a file, an empty directory and a full one. Every attempt must be
/// refused as taken with the tree as it was. Then a file and a directory
/// each take a free name inside a subdirectory.
fn refuses_every_taken_name(give: impl Fn(&Dir, &Path, &Path) -> io::Result<()>) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = open(&tmp);
    let at = |rel: &str| tmp.path().join(rel);
    stdfs::write(at("a.txt"), "a").unwrap();
    stdfs::write(at("b.txt"), "b").unwrap();
    stdfs::create_dir(at("src")).unwrap();
    stdfs::write(at("src/inner.txt"), "inner").unwrap();
    stdfs::create_dir(at("empty")).unwrap();
    stdfs::create_dir(at("full")).unwrap();
    stdfs::write(at("full/x.txt"), "x").unwrap();
    let before = snapshot(tmp.path());

    for (from, to) in [
        ("a.txt", "b.txt"),
        ("a.txt", "empty"),
        ("a.txt", "full"),
        ("src", "empty"),
        ("src", "full"),
        ("src", "b.txt"),
    ] {
        let error = give(&dir, Path::new(from), Path::new(to))
            .expect_err(&format!("{from} took the held name {to}"));
        assert_eq!(
            error.kind(),
            io::ErrorKind::AlreadyExists,
            "{from} onto {to}: {error}"
        );
        assert_eq!(
            snapshot(tmp.path()),
            before,
            "{from} onto {to} changed the tree"
        );
    }

    give(&dir, Path::new("a.txt"), Path::new("src/moved.txt")).unwrap();
    give(&dir, Path::new("full"), Path::new("src/full")).unwrap();
    assert_eq!(
        snapshot(tmp.path()),
        tree(&[
            ("b.txt", "b"),
            ("empty", "/"),
            ("src", "/"),
            ("src/full", "/"),
            ("src/full/x.txt", "x"),
            ("src/inner.txt", "inner"),
            ("src/moved.txt", "a"),
        ])
    );
    assert_no_reserved(tmp.path());
}

#[test]
fn the_native_arm_refuses_an_existing_file_or_empty_directory() {
    refuses_every_taken_name(moved);
    refuses_every_taken_name(published);
}

/// A file another writer creates after every look and before the call that
/// gives the stage its name is refused by that call itself.
#[test]
fn the_native_arm_keeps_a_file_that_lands_at_the_destination_first() {
    use std::cell::Cell;
    use std::rc::Rc;

    // The platform's own arm, held so the hook below cannot outlive the test.
    let _native = hooks::force(hooks::Arm::Native);
    let tmp = tempfile::tempdir().unwrap();
    let dir = open(&tmp);
    let (stage, out) = (tmp.path().join(".stage"), tmp.path().join("out.txt"));
    stdfs::write(&stage, "mine").unwrap();
    let landed = Rc::new(Cell::new(false));
    hooks::at(hooks::Point::Publish, {
        let (landed, out) = (Rc::clone(&landed), out.clone());
        move || {
            landed.set(true);
            stdfs::write(out, "theirs")
        }
    });

    let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

    assert!(landed.get());
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(read(&out), "theirs");
    assert_eq!(read(&stage), "mine");
    assert_no_reserved(tmp.path());
}

#[test]
fn a_published_stage_takes_a_free_name_and_a_refused_stage_stays_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = open(&tmp);
    let at = |rel: &str| tmp.path().join(rel);

    stdfs::write(at(".stage"), "first").unwrap();
    published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap();
    assert_eq!(read(&at("out.txt")), "first");
    assert!(absent(&at(".stage")));

    stdfs::write(at(".stage"), "second").unwrap();
    let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(read(&at("out.txt")), "first");
    assert_eq!(read(&at(".stage")), "second");

    stdfs::create_dir_all(at(".dstage/sub")).unwrap();
    stdfs::write(at(".dstage/a.txt"), "a").unwrap();
    stdfs::write(at(".dstage/sub/b.txt"), "b").unwrap();
    let staged = snapshot(&at(".dstage"));
    published(&dir, Path::new(".dstage"), Path::new("tree")).unwrap();
    assert_eq!(snapshot(&at("tree")), staged);
    assert!(absent(&at(".dstage")));

    stdfs::create_dir(at(".dstage")).unwrap();
    stdfs::write(at(".dstage/c.txt"), "c").unwrap();
    let error = published(&dir, Path::new(".dstage"), Path::new("tree")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(snapshot(&at("tree")), staged);
    assert_eq!(snapshot(&at(".dstage")), tree(&[("c.txt", "c")]));
    assert_no_reserved(tmp.path());
}

#[test]
fn a_file_moved_aside_comes_back_by_publish_inode_and_never_onto_a_taken_name() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = open(&tmp);
    let notes = tmp.path().join("notes");
    stdfs::create_dir(&notes).unwrap();
    stdfs::write(notes.join("a.txt"), "mine").unwrap();
    let hidden_leaf = |hidden: &Path| {
        assert_eq!(
            hidden.parent(),
            Some(Path::new("notes")),
            "{}",
            hidden.display()
        );
        let leaf = hidden.file_name().unwrap().to_string_lossy().into_owned();
        assert!(leaf.starts_with(".chan-write-new-"), "{leaf}");
        leaf
    };

    let hidden = move_aside(&dir, Path::new("notes/a.txt")).unwrap();
    let leaf = hidden_leaf(&hidden);
    assert_eq!(snapshot(&notes), tree(&[(leaf.as_str(), "mine")]));
    publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap();
    assert_eq!(snapshot(&notes), tree(&[("a.txt", "mine")]));

    let hidden = move_aside(&dir, Path::new("notes/a.txt")).unwrap();
    let leaf = hidden_leaf(&hidden);
    stdfs::write(notes.join("a.txt"), "theirs").unwrap();
    let error = publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(
        snapshot(&notes),
        tree(&[("a.txt", "theirs"), (leaf.as_str(), "mine")])
    );
    publish_inode(&dir, &hidden, Path::new("notes/b.txt")).unwrap();
    assert_eq!(
        snapshot(&notes),
        tree(&[("a.txt", "theirs"), ("b.txt", "mine")])
    );
    assert_no_reserved(tmp.path());
}

/// A scratch directory on the filesystem `CHAN_NO_REPLACE_TEST_DIR` names,
/// such as an sshfs mount, for a run of the unforced primitives on a real
/// filesystem. Without the variable the test fails: a skip must not read as
/// a pass.
fn mount_scratch() -> tempfile::TempDir {
    let Some(root) = std::env::var_os("CHAN_NO_REPLACE_TEST_DIR") else {
        panic!(
            "CHAN_NO_REPLACE_TEST_DIR is not set: name a directory on the filesystem to test, \
             such as an sshfs mount"
        );
    };
    tempfile::tempdir_in(root).unwrap()
}

/// Which arm the last operation on this thread took: `native`; the
/// fallback's `link` or `copy` when the fallback placed a file; `fallback`
/// when it placed none (a refusal, a directory move); `none` when no arm ran.
fn arm_taken() -> &'static str {
    let file_arm = hooks::file_arm();
    match hooks::native_ran() {
        Some(true) => "native",
        Some(false) => match file_arm {
            Some(hooks::Arm::Link) => "link",
            Some(hooks::Arm::Copy) => "copy",
            _ => "fallback",
        },
        None => "none",
    }
}

/// The arm `CHAN_NO_REPLACE_EXPECT_ARM` names, when it is set: `native`,
/// `link` or `copy`. Any other value fails the test.
fn expected_arm() -> Option<&'static str> {
    let value = std::env::var_os("CHAN_NO_REPLACE_EXPECT_ARM")?;
    let arm = ["native", "link", "copy"]
        .into_iter()
        .find(|arm| value == *arm);
    if arm.is_none() {
        panic!("CHAN_NO_REPLACE_EXPECT_ARM is {value:?}: set it to native, link or copy");
    }
    arm
}

/// Fail when an arm is `expected` and the operation took another. Only an
/// operation that places a file through the fallback tells `link` from
/// `copy`; for any other, both expect the fallback.
fn assert_arm(expected: Option<&str>, taken: &str, places_a_file: bool, what: &str) {
    let Some(expected) = expected else {
        return;
    };
    let want = if places_a_file || expected == "native" {
        expected
    } else {
        "fallback"
    };
    assert_eq!(
        taken, want,
        "{what}: the {taken} arm ran, CHAN_NO_REPLACE_EXPECT_ARM is {expected}"
    );
}

/// The names `mount_*` tests refuse to take: a file, an empty directory
/// and a full one. Answers the tree as it was made.
fn held_names(tmp: &tempfile::TempDir) -> Vec<(String, String)> {
    let at = |rel: &str| tmp.path().join(rel);
    stdfs::write(at("file.txt"), "file").unwrap();
    stdfs::create_dir(at("empty")).unwrap();
    stdfs::create_dir(at("full")).unwrap();
    stdfs::write(at("full/x.txt"), "x").unwrap();
    snapshot(tmp.path())
}

/// A staged directory, published on the filesystem `CHAN_NO_REPLACE_TEST_DIR`
/// names, is refused at each held name and takes a free one; each step
/// prints the arm it took. `CHAN_NO_REPLACE_EXPECT_ARM`, when set to
/// `native`, `link` or `copy`, makes the test fail unless that arm ran: the
/// publication at the free name places the staged files, so it must be that
/// arm exactly; a refusal places none, so there `link` and `copy` expect the
/// fallback.
#[test]
#[ignore = "runs on the filesystem CHAN_NO_REPLACE_TEST_DIR names"]
fn on_a_named_filesystem_a_staged_directory_is_published_without_replacing() {
    let expected = expected_arm();
    let tmp = mount_scratch();
    let dir = open(&tmp);
    stdfs::create_dir_all(tmp.path().join(".stage/sub")).unwrap();
    stdfs::write(tmp.path().join(".stage/a.txt"), "a").unwrap();
    stdfs::write(tmp.path().join(".stage/sub/b.txt"), "b").unwrap();
    let staged = snapshot(&tmp.path().join(".stage"));
    let before = held_names(&tmp);

    for held in ["file.txt", "empty", "full"] {
        let error = published(&dir, Path::new(".stage"), Path::new(held)).unwrap_err();
        let taken = arm_taken();
        println!("publish onto {held}: refused by the {taken} arm");
        assert_eq!(
            error.kind(),
            io::ErrorKind::AlreadyExists,
            "{held}: {error}"
        );
        assert_eq!(snapshot(tmp.path()), before, "{held}");
        assert_arm(expected, taken, false, &format!("publish onto {held}"));
    }
    published(&dir, Path::new(".stage"), Path::new("tree")).unwrap();
    let taken = arm_taken();
    println!("publish onto a free name: the {taken} arm");
    assert_arm(expected, taken, true, "publish onto a free name");
    assert_eq!(snapshot(&tmp.path().join("tree")), staged);
    assert!(absent(&tmp.path().join(".stage")));
    assert_no_reserved(tmp.path());
}

/// A directory, moved on the filesystem `CHAN_NO_REPLACE_TEST_DIR` names, is
/// refused at each held name and takes a free one; each step prints the arm
/// it took. `CHAN_NO_REPLACE_EXPECT_ARM`, when set to `native`, `link` or
/// `copy`, makes the test fail unless that arm ran. A directory move has no
/// link or copy step, so `link` and `copy` both expect the fallback's
/// directory move.
#[test]
#[ignore = "runs on the filesystem CHAN_NO_REPLACE_TEST_DIR names"]
fn on_a_named_filesystem_a_directory_is_moved_without_replacing() {
    let expected = expected_arm();
    let tmp = mount_scratch();
    let dir = open(&tmp);
    stdfs::create_dir(tmp.path().join("src")).unwrap();
    stdfs::write(tmp.path().join("src/inner.txt"), "inner").unwrap();
    let before = held_names(&tmp);

    for held in ["file.txt", "empty", "full"] {
        let error = moved(&dir, Path::new("src"), Path::new(held)).unwrap_err();
        let taken = arm_taken();
        println!("move onto {held}: refused by the {taken} arm");
        assert_eq!(
            error.kind(),
            io::ErrorKind::AlreadyExists,
            "{held}: {error}"
        );
        assert_eq!(snapshot(tmp.path()), before, "{held}");
        assert_arm(expected, taken, false, &format!("move onto {held}"));
    }
    moved(&dir, Path::new("src"), Path::new("moved")).unwrap();
    let taken = arm_taken();
    println!("move onto a free name: the {taken} arm");
    assert_arm(expected, taken, false, "move onto a free name");
    assert_eq!(
        snapshot(&tmp.path().join("moved")),
        tree(&[("inner.txt", "inner")])
    );
    assert!(absent(&tmp.path().join("src")));
    assert_no_reserved(tmp.path());
}

#[cfg(unix)]
mod unix {
    use super::*;
    use hooks::{Arm, Point};
    use std::cell::Cell;
    use std::io::Write as _;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Barrier};
    use std::time::Duration;

    fn meta(path: &Path) -> stdfs::Metadata {
        stdfs::symlink_metadata(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    fn ino(path: &Path) -> u64 {
        meta(path).ino()
    }

    fn nlink(path: &Path) -> u64 {
        meta(path).nlink()
    }

    fn mode(path: &Path) -> u32 {
        meta(path).mode() & 0o7777
    }

    fn injected() -> io::Error {
        io::Error::other("injected failure")
    }

    fn is_injected(error: &io::Error) -> bool {
        error.to_string() == "injected failure"
    }

    fn open_at(root: &Path) -> Dir {
        Dir::open_ambient_dir(root, cap_std::ambient_authority()).unwrap()
    }

    /// Set `hook` at `point` and answer a flag the hook raises when it runs:
    /// an interference that never happened proves nothing.
    fn at(point: Point, hook: impl FnOnce() -> io::Result<()> + 'static) -> Rc<Cell<bool>> {
        let fired = Rc::new(Cell::new(false));
        let flag = Rc::clone(&fired);
        hooks::at(point, move || {
            flag.set(true);
            hook()
        });
        fired
    }

    fn mkfifo(path: &Path) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Put another file at `path` the way an editor saves one: write a
    /// sibling and rename it over the name. Answers the new file's inode.
    fn replace_by_rename(path: &Path, text: &str) -> io::Result<u64> {
        let mut sibling = path.as_os_str().to_owned();
        sibling.push(".theirs");
        stdfs::write(&sibling, text)?;
        let inode = stdfs::symlink_metadata(&sibling)?.ino();
        stdfs::rename(&sibling, path)?;
        Ok(inode)
    }

    fn assert_taken(error: &io::Error) {
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    }

    /// A destination the publication created and wrote, and that was no
    /// longer its own when it was proved: never a taken name, which reads
    /// as nothing published, nor a missing path.
    fn assert_lost(error: &io::Error) {
        assert!(was_lost_after_create(error), "{error}");
        assert!(
            !matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
            ),
            "{:?}: {error}",
            error.kind()
        );
    }

    #[test]
    fn each_fallback_arm_refuses_an_existing_file_or_directory_of_either_kind() {
        for arm in [Arm::Link, Arm::Copy] {
            let _forced = hooks::force(arm);
            refuses_every_taken_name(published);
        }
        let _forced = hooks::force(Arm::Link);
        refuses_every_taken_name(moved);
    }

    #[test]
    fn the_link_arm_keeps_a_file_that_lands_at_the_destination_first() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (stage, out) = (tmp.path().join(".stage"), tmp.path().join("out.txt"));
        stdfs::write(&stage, "mine").unwrap();
        let staged = ino(&stage);
        let landed = at(Point::Publish, {
            let out = out.clone();
            move || stdfs::write(out, "theirs")
        });

        let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

        assert!(landed.get());
        assert_taken(&error);
        assert_eq!(read(&out), "theirs");
        assert_eq!(nlink(&out), 1);
        assert_eq!(read(&stage), "mine");
        assert_eq!((ino(&stage), nlink(&stage)), (staged, 1));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn of_two_link_arm_publishes_to_one_name_one_lands_and_the_other_keeps_its_stage() {
        for round in 0..50 {
            let tmp = tempfile::tempdir().unwrap();
            let stages = [tmp.path().join(".stage-0"), tmp.path().join(".stage-1")];
            let texts = ["zero", "one"];
            for (stage, text) in stages.iter().zip(texts) {
                stdfs::write(stage, text).unwrap();
            }
            let inodes = [ino(&stages[0]), ino(&stages[1])];
            let barrier = Barrier::new(2);
            let results: Vec<io::Result<()>> = std::thread::scope(|scope| {
                let racers: Vec<_> = (0..2)
                    .map(|i| {
                        let (barrier, root) = (&barrier, tmp.path());
                        scope.spawn(move || {
                            let _forced = hooks::force(Arm::Link);
                            let dir = open_at(root);
                            let stage = format!(".stage-{i}");
                            barrier.wait();
                            published(&dir, Path::new(&stage), Path::new("dst.txt"))
                        })
                    })
                    .collect();
                racers
                    .into_iter()
                    .map(|racer| racer.join().unwrap())
                    .collect()
            });

            let winners: Vec<usize> = (0..2).filter(|&i| results[i].is_ok()).collect();
            assert_eq!(winners.len(), 1, "round {round}: {results:?}");
            let (winner, loser) = (winners[0], 1 - winners[0]);
            assert_taken(results[loser].as_ref().unwrap_err());
            let dst = tmp.path().join("dst.txt");
            assert_eq!(read(&dst), texts[winner], "round {round}");
            assert_eq!((ino(&dst), nlink(&dst)), (inodes[winner], 1));
            assert!(absent(&stages[winner]), "round {round}");
            assert_eq!(read(&stages[loser]), texts[loser], "round {round}");
            assert_eq!(
                (ino(&stages[loser]), nlink(&stages[loser])),
                (inodes[loser], 1)
            );
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn the_copy_arm_refuses_a_taken_name_and_writes_through_an_owner_only_file() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (stage, out) = (tmp.path().join(".stage"), tmp.path().join("out.txt"));
        stdfs::write(&stage, "staged").unwrap();
        stdfs::set_permissions(&stage, stdfs::Permissions::from_mode(0o640)).unwrap();
        let staged = ino(&stage);

        stdfs::write(&out, "theirs").unwrap();
        let theirs = (ino(&out), mode(&out));
        let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();
        assert_taken(&error);
        assert_eq!(read(&out), "theirs");
        assert_eq!((ino(&out), mode(&out)), theirs);
        assert_eq!(read(&stage), "staged");
        stdfs::remove_file(&out).unwrap();

        let seen = Rc::new(Cell::new(None));
        let copying = at(Point::Copy, {
            let (seen, out) = (Rc::clone(&seen), out.clone());
            move || {
                let meta = stdfs::symlink_metadata(out)?;
                seen.set(Some((meta.mode() & 0o7777, meta.len())));
                Ok(())
            }
        });
        published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap();

        assert!(copying.get());
        assert_eq!(seen.get(), Some((0o600, 0)), "(mode, length) while copying");
        assert_eq!(read(&out), "staged");
        assert_eq!(mode(&out), 0o640);
        assert_ne!(ino(&out), staged, "the copy arm writes a new file");
        assert!(absent(&stage));
        assert_no_reserved(tmp.path());
    }

    /// A copy that fails once its destination is created, at the first read
    /// of the created file's identity or while it copies, removes the file it
    /// created and keeps the stage.
    #[test]
    fn a_failed_copy_withdraws_the_destination_it_created() {
        for point in [Point::Created, Point::Copy] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let (stage, out) = (tmp.path().join(".stage"), tmp.path().join("out.txt"));
            stdfs::write(&stage, "staged").unwrap();
            let staged = ino(&stage);
            let created = Rc::new(Cell::new(false));
            let failing = at(point, {
                let (created, out) = (Rc::clone(&created), out.clone());
                move || {
                    created.set(stdfs::symlink_metadata(out).is_ok());
                    Err(injected())
                }
            });

            let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

            assert!(failing.get(), "{point:?}");
            assert!(is_injected(&error), "{point:?}: {error}");
            assert!(
                created.get(),
                "{point:?}: the destination existed when the copy failed"
            );
            assert!(absent(&out), "{point:?}: {:?}", snapshot(tmp.path()));
            assert_eq!(read(&stage), "staged", "{point:?}");
            assert_eq!(ino(&stage), staged, "{point:?}");
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn a_failed_copy_keeps_a_file_another_writer_put_at_the_destination() {
        for point in [Point::Created, Point::Copy, Point::CopyFailed] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let (stage, out) = (tmp.path().join(".stage"), tmp.path().join("out.txt"));
            stdfs::write(&stage, "staged").unwrap();
            let theirs = Rc::new(Cell::new(0));
            let replace = {
                let (theirs, out) = (Rc::clone(&theirs), out.clone());
                move || {
                    theirs.set(replace_by_rename(&out, "theirs")?);
                    Ok(())
                }
            };
            let fired = if point == Point::CopyFailed {
                vec![
                    at(Point::Copy, || Err(injected())),
                    at(Point::CopyFailed, replace),
                ]
            } else {
                vec![at(point, move || replace().and(Err(injected())))]
            };

            let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

            assert!(fired.iter().all(|fired| fired.get()), "{point:?}");
            assert!(is_injected(&error), "{point:?}: {error}");
            assert_eq!(read(&out), "theirs", "{point:?}");
            assert_eq!(ino(&out), theirs.get(), "{point:?}");
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "staged"), ("out.txt", "theirs")]),
                "{point:?}"
            );
            assert_no_reserved(tmp.path());
        }
    }

    /// Publish the file stage `.stage` to `out.txt`, as a tracked
    /// publication or an untracked one.
    fn publish_stage_file(dir: &Dir, tracked: bool) -> io::Result<()> {
        let stage = PrivateStage::claimed(Path::new(".stage"));
        if tracked {
            publish_tracked(dir, stage, Path::new("out.txt")).map(drop)
        } else {
            publish(dir, stage, Path::new("out.txt"))
        }
    }

    #[test]
    fn the_copy_arm_refuses_a_destination_replaced_while_it_copies() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let out = tmp.path().join("out.txt");
            stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
            let theirs = Rc::new(Cell::new(0));
            let replaced = at(Point::Copy, {
                let (theirs, out) = (Rc::clone(&theirs), out.clone());
                move || {
                    theirs.set(replace_by_rename(&out, "theirs")?);
                    Ok(())
                }
            });

            let error = publish_stage_file(&dir, tracked).unwrap_err();

            assert!(replaced.get(), "tracked {tracked}");
            assert_lost(&error);
            assert_eq!(ino(&out), theirs.get(), "tracked {tracked}");
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "staged"), ("out.txt", "theirs")]),
                "tracked {tracked}"
            );
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn the_copy_arm_refuses_a_destination_removed_while_it_copies() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
            let removed = at(Point::Copy, {
                let out = tmp.path().join("out.txt");
                move || stdfs::remove_file(out)
            });

            let error = publish_stage_file(&dir, tracked).unwrap_err();

            assert!(removed.get(), "tracked {tracked}");
            assert_lost(&error);
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "staged")]),
                "tracked {tracked}"
            );
            assert_no_reserved(tmp.path());
        }
    }

    /// Only the length tells an untracked publication that another writer
    /// wrote into the file it created: it does not read the copy back.
    #[test]
    fn the_copy_arm_refuses_a_destination_another_writer_wrote_into_while_it_copies() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
            let wrote = at(Point::Copy, {
                let out = tmp.path().join("out.txt");
                move || {
                    stdfs::OpenOptions::new()
                        .append(true)
                        .open(out)?
                        .write_all(b"theirs and more")
                }
            });

            let error = publish_stage_file(&dir, tracked).unwrap_err();

            assert!(wrote.get(), "tracked {tracked}");
            assert_lost(&error);
            // The copy wrote its six bytes over the start of theirs; the
            // mixed file is left where it is, and the stage keeps its bytes.
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "staged"), ("out.txt", "staged and more")]),
                "tracked {tracked}"
            );
            assert_no_reserved(tmp.path());
        }
    }

    /// A create that made and wrote its destination through the copy arm,
    /// and lost it while it copied, exposed bytes at the name: for either
    /// kind of create it is a write conflict naming the file there now, never
    /// a taken name, which callers read as nothing published, nor a missing
    /// path.
    #[test]
    fn a_create_that_loses_its_copied_destination_is_a_write_conflict() {
        use crate::fs_ops::{self, AtomicWriteDestination, AtomicWriteKind, Publication};

        for publication in [Publication::CreateNew, Publication::CreateOnly] {
            for replaced in [true, false] {
                let case = format!("{publication:?}, replaced {replaced}");
                let _forced = hooks::force(Arm::Copy);
                let tmp = tempfile::tempdir().unwrap();
                let dir = open(&tmp);
                let out = tmp.path().join("out.txt");
                let lost = at(Point::Copy, {
                    let out = out.clone();
                    move || {
                        if replaced {
                            replace_by_rename(&out, "theirs").map(drop)
                        } else {
                            stdfs::remove_file(&out)
                        }
                    }
                });

                let result = fs_ops::atomic_write_stream_in(
                    &dir,
                    Path::new("out.txt"),
                    AtomicWriteDestination::Create,
                    AtomicWriteKind::Bytes,
                    64,
                    false,
                    publication,
                    |sink| sink.write_chunk(b"mine"),
                );

                assert!(lost.get(), "{case}");
                let theirs = replaced.then(|| {
                    let modified = meta(&out).modified().unwrap();
                    let since = modified.duration_since(std::time::UNIX_EPOCH).unwrap();
                    i64::try_from(since.as_nanos()).unwrap()
                });
                match result {
                    Err(crate::ChanError::WriteConflict { current_mtime_ns }) => {
                        assert_eq!(current_mtime_ns, theirs, "{case}");
                    }
                    other => panic!("{case}: {other:?}"),
                }
                let left = if replaced {
                    tree(&[("out.txt", "theirs")])
                } else {
                    tree(&[])
                };
                assert_eq!(snapshot(tmp.path()), left, "{case}");
                assert_no_reserved(tmp.path());
            }
        }
    }

    /// The copy-arm fault other crates' tests arm: the next file publication
    /// into the armed folder takes the copy arm and loses its destination as
    /// the fault says, and the one after it does not; a publication into
    /// another folder is untouched; a guard dropped unmet leaves nothing
    /// armed.
    #[test]
    fn a_copy_arm_fault_reaches_only_the_next_file_publication_into_its_folder() {
        use crate::no_replace::copy_arm_faults::{arm, Interference, REPLACEMENT};

        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let armed = tmp.path().join("armed");
        for folder in ["armed", "other"] {
            stdfs::create_dir(tmp.path().join(folder)).unwrap();
        }
        // Publish a fresh stage beside `rel` to `rel`, and answer the result
        // with the arm it took.
        let publish_staged = |rel: &str| {
            let stage = Path::new(rel).with_file_name(".stage");
            stdfs::write(tmp.path().join(&stage), "staged").unwrap();
            let result = published(&dir, &stage, Path::new(rel));
            (result, hooks::native_ran(), hooks::file_arm())
        };
        let theirs = std::str::from_utf8(REPLACEMENT).unwrap();

        for (interference, left) in [
            (Interference::Replaced, Some(theirs)),
            (Interference::Removed, None),
        ] {
            let case = format!("{interference:?}");
            let _fault = arm(&armed, interference).unwrap();

            let (other, native, file_arm) = publish_staged(&format!("other/{case}.txt"));
            other.unwrap();
            assert_eq!((native, file_arm), (Some(true), None), "{case}: other");

            let (lost, native, file_arm) = publish_staged(&format!("armed/{case}.txt"));
            let error = lost.unwrap_err();
            assert!(was_lost_after_create(&error), "{case}: {error}");
            assert_eq!((native, file_arm), (None, Some(Arm::Copy)), "{case}");
            let mut expected = vec![(".stage", "staged")];
            let name = format!("{case}.txt");
            if let Some(left) = left {
                expected.push((name.as_str(), left));
            }
            assert_eq!(snapshot(&armed), tree(&expected), "{case}");
            stdfs::remove_file(armed.join(".stage")).unwrap();

            let (next, native, file_arm) = publish_staged(&format!("armed/{case}-next.txt"));
            next.unwrap();
            assert_eq!((native, file_arm), (Some(true), None), "{case}: next");
            stdfs::remove_dir_all(&armed).unwrap();
            stdfs::create_dir(&armed).unwrap();
        }

        drop(arm(&armed, Interference::Removed).unwrap());
        let (unmet, native, file_arm) = publish_staged("armed/unmet.txt");
        unmet.unwrap();
        assert_eq!((native, file_arm), (Some(true), None), "unmet");
        assert_eq!(snapshot(&armed), tree(&[("unmet.txt", "staged")]));
        assert_no_reserved(tmp.path());
    }

    /// A file another writer rewrites in place, to the same length, after the
    /// copy is synced: a verified copy reads it back and refuses it; an
    /// untracked single publication checks the name and the length only.
    #[test]
    fn a_verified_copy_refuses_a_same_length_overwrite_after_its_sync() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
            let rewrote = at(Point::CopySynced, {
                let out = tmp.path().join("out.txt");
                move || stdfs::write(out, "THEIRS")
            });

            let published = publish_stage_file(&dir, tracked);

            assert!(rewrote.get(), "tracked {tracked}");
            if tracked {
                assert_lost(&published.unwrap_err());
                assert_eq!(
                    snapshot(tmp.path()),
                    tree(&[(".stage", "staged"), ("out.txt", "THEIRS")])
                );
            } else {
                published.unwrap();
                assert_eq!(snapshot(tmp.path()), tree(&[("out.txt", "THEIRS")]));
            }
            assert_no_reserved(tmp.path());
        }

        // A directory install verifies every copy, tracked or not.
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        stdfs::create_dir(&stage).unwrap();
        stdfs::write(stage.join("a.txt"), "staged").unwrap();
        let rewrote = at(Point::CopySynced, {
            let out = tmp.path().join("tree/a.txt");
            move || stdfs::write(out, "THEIRS")
        });

        let error = published(&dir, Path::new(".stage"), Path::new("tree")).unwrap_err();

        assert!(rewrote.get());
        assert_lost(&error);
        assert_eq!(taken_child(&error), None);
        assert_eq!(
            snapshot(&tmp.path().join("tree")),
            tree(&[("a.txt", "THEIRS")])
        );
        assert_eq!(snapshot(&stage), tree(&[("a.txt", "staged")]));
        assert_no_reserved(tmp.path());
    }

    /// Another writer writes into the first file of a directory install
    /// while it is copied, and takes the second file's name. The first file
    /// holds the other writer's bytes, so the install never records it as
    /// its own and never withdraws it.
    #[test]
    fn a_directory_install_leaves_a_file_another_writer_wrote_into_while_it_was_copied() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        stdfs::create_dir(&stage).unwrap();
        stdfs::write(stage.join("a.txt"), "X").unwrap();
        stdfs::write(stage.join("b.txt"), "B").unwrap();
        let dest = tmp.path().join("out");
        let wrote = at(Point::Copy, {
            let dest = dest.clone();
            move || {
                stdfs::write(dest.join("a.txt"), "ABCDE")?;
                stdfs::write(dest.join("b.txt"), "rival")
            }
        });

        let error = publish_tracked(
            &dir,
            PrivateStage::claimed(Path::new(".stage")),
            Path::new("out"),
        )
        .unwrap_err();

        assert!(wrote.get());
        assert_lost(&error);
        assert_eq!(taken_child(&error), None);
        // The copy wrote its one byte over the start of theirs.
        assert_eq!(
            snapshot(&dest),
            tree(&[("a.txt", "XBCDE"), ("b.txt", "rival")])
        );
        assert_eq!(snapshot(&stage), tree(&[("a.txt", "X"), ("b.txt", "B")]));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn the_copy_arm_refuses_a_stage_that_grew_while_it_was_copied() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        stdfs::write(&stage, "staged").unwrap();
        let grew = at(Point::Copy, {
            let stage = stage.clone();
            move || {
                stdfs::OpenOptions::new()
                    .append(true)
                    .open(stage)?
                    .write_all(b" and more")
            }
        });

        let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

        assert!(grew.get());
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        // The destination held only what this call wrote, so it is gone.
        assert_eq!(snapshot(tmp.path()), tree(&[(".stage", "staged and more")]));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_failed_copy_leaves_a_destination_another_writer_wrote_into() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
        let failing = at(Point::Copy, {
            let out = tmp.path().join("out.txt");
            move || {
                stdfs::OpenOptions::new()
                    .append(true)
                    .open(out)?
                    .write_all(b"theirs")?;
                Err(injected())
            }
        });

        let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

        assert!(failing.get());
        assert!(is_injected(&error), "{error}");
        assert_eq!(
            snapshot(tmp.path()),
            tree(&[(".stage", "staged"), ("out.txt", "theirs")])
        );
        assert_no_reserved(tmp.path());
    }

    /// Another writer rewrites the created file in place, to the length the
    /// copy wrote, once the copy's bytes are in, and the copy then fails at
    /// its sync: the name and the length are still the copy's, the bytes are
    /// not, so the file is left.
    #[test]
    fn a_failed_copy_leaves_a_destination_rewritten_in_place_to_the_same_length() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let out = tmp.path().join("out.txt");
            stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
            let created = Rc::new(Cell::new(0));
            let failing = at(Point::CopySynced, {
                let (created, out) = (Rc::clone(&created), out.clone());
                move || {
                    created.set(stdfs::symlink_metadata(&out)?.ino());
                    stdfs::OpenOptions::new()
                        .write(true)
                        .open(&out)?
                        .write_all(b"THEIRS")?;
                    Err(injected())
                }
            });

            let error = publish_stage_file(&dir, tracked).unwrap_err();

            assert!(failing.get(), "tracked {tracked}");
            assert!(is_injected(&error), "tracked {tracked}: {error}");
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "staged"), ("out.txt", "THEIRS")]),
                "tracked {tracked}"
            );
            assert_eq!(ino(&out), created.get(), "tracked {tracked}");
            assert_no_reserved(tmp.path());
        }
    }

    /// With no other writer, a copy that fails once all its bytes are in
    /// removes the file it created and wrote.
    #[test]
    fn a_copy_that_fails_after_its_bytes_are_in_removes_the_file_it_wrote() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let out = tmp.path().join("out.txt");
        stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
        let held = Rc::new(std::cell::RefCell::new(String::new()));
        let failing = at(Point::CopySynced, {
            let (held, out) = (Rc::clone(&held), out.clone());
            move || {
                *held.borrow_mut() = stdfs::read_to_string(&out)?;
                Err(injected())
            }
        });

        let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

        assert!(failing.get());
        assert!(is_injected(&error), "{error}");
        assert_eq!(*held.borrow(), "staged", "the bytes were in when it failed");
        assert_eq!(snapshot(tmp.path()), tree(&[(".stage", "staged")]));
        assert_no_reserved(tmp.path());
    }

    /// Another writer puts its own file at the stage name while the copy
    /// runs: the copy publishes the staged file it holds open, and leaves the
    /// other file at the stage name.
    #[test]
    fn the_copy_arm_leaves_another_file_put_at_the_stage_name_while_it_copies() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let stage = tmp.path().join(".stage");
            stdfs::write(&stage, "staged").unwrap();
            let rival = Rc::new(Cell::new(0));
            let swapped = at(Point::Copy, {
                let (rival, stage) = (Rc::clone(&rival), stage.clone());
                move || {
                    rival.set(replace_by_rename(&stage, "rival")?);
                    Ok(())
                }
            });

            publish_stage_file(&dir, tracked).unwrap();

            assert!(swapped.get(), "tracked {tracked}");
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "rival"), ("out.txt", "staged")]),
                "tracked {tracked}"
            );
            assert_eq!(ino(&stage), rival.get(), "tracked {tracked}");
            assert_no_reserved(tmp.path());
        }
    }

    /// Another writer puts its own file at the stage name right after the
    /// link arm linked the staged file to the destination: the staged file
    /// keeps the destination name, and the other file the stage name.
    #[test]
    fn the_link_arm_leaves_another_file_put_at_the_stage_name_after_its_link() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Link);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let (stage, out) = (tmp.path().join(".stage"), tmp.path().join("out.txt"));
            stdfs::write(&stage, "staged").unwrap();
            let staged = ino(&stage);
            let rival = Rc::new(Cell::new(0));
            let swapped = at(Point::Linked, {
                let (rival, stage) = (Rc::clone(&rival), stage.clone());
                move || {
                    rival.set(replace_by_rename(&stage, "rival")?);
                    Ok(())
                }
            });

            publish_stage_file(&dir, tracked).unwrap();

            assert!(swapped.get(), "tracked {tracked}");
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "rival"), ("out.txt", "staged")]),
                "tracked {tracked}"
            );
            assert_eq!((ino(&out), nlink(&out)), (staged, 1), "tracked {tracked}");
            assert_eq!(ino(&stage), rival.get(), "tracked {tracked}");
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn the_copy_arm_refuses_a_stage_name_that_now_holds_another_file() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        let mut create = cap_std::fs::OpenOptions::new();
        create.write(true).create_new(true);
        // Held open to the end, so the other file cannot reuse its inode.
        let mut made = dir.open_with(".stage", &create).unwrap();
        made.write_all(b"staged").unwrap();
        let swapped = at(Point::Publish, {
            let stage = stage.clone();
            move || {
                stdfs::remove_file(&stage)?;
                stdfs::write(&stage, "another")
            }
        });

        let error = publish(
            &dir,
            PrivateStage::created_as(Path::new(".stage"), &made).unwrap(),
            Path::new("out.txt"),
        )
        .unwrap_err();

        assert!(swapped.get());
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert_eq!(snapshot(tmp.path()), tree(&[(".stage", "another")]));
        assert_no_reserved(tmp.path());
        drop(made);
    }

    /// The file a stage's maker made is the stage, whatever its name holds
    /// later: a name that holds another file is refused by every arm before
    /// anything is exposed.
    #[test]
    fn a_stage_name_that_no_longer_holds_its_makers_file_is_refused_before_publishing() {
        for arm in [Arm::Native, Arm::Link, Arm::Copy] {
            let _forced = hooks::force(arm);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let stage = tmp.path().join(".stage");
            let mut create = cap_std::fs::OpenOptions::new();
            create.write(true).create_new(true);
            // Held open to the end, so the other file cannot reuse its inode.
            let mut made = dir.open_with(".stage", &create).unwrap();
            made.write_all(b"staged").unwrap();
            let staged = PrivateStage::created_as(Path::new(".stage"), &made).unwrap();
            replace_by_rename(&stage, "another").unwrap();

            let error = publish(&dir, staged, Path::new("out.txt")).unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{arm:?}: {error}");
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "another")]),
                "{arm:?}"
            );
            drop(made);
        }
    }

    /// The stage is moved away and a symlink to it put at its name: the
    /// symlink leads to the very file the maker holds, so only an open that
    /// refuses to follow it keeps the copy from reading through it.
    #[test]
    fn the_copy_arm_reads_nothing_through_a_symlink_to_the_moved_stage() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        stdfs::write(&stage, "staged").unwrap();
        // Held open to the end, so no other file can reuse its inode.
        let made = dir.open(".stage").unwrap();
        let moved = at(Point::Publish, {
            let (stage, elsewhere) = (stage.clone(), tmp.path().join("elsewhere"));
            move || {
                stdfs::rename(&stage, elsewhere)?;
                std::os::unix::fs::symlink("elsewhere", &stage)
            }
        });

        let error = publish_tracked(
            &dir,
            PrivateStage::created_as(Path::new(".stage"), &made).unwrap(),
            Path::new("out.txt"),
        )
        .unwrap_err();

        assert!(moved.get());
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert_eq!(
            snapshot(tmp.path()),
            tree(&[(".stage", "-> elsewhere"), ("elsewhere", "staged")])
        );
        assert_no_reserved(tmp.path());
        drop(made);
    }

    /// What a claimed stage is comes from one look before anything is
    /// exposed, not from the name after another writer had a chance at it.
    #[test]
    fn the_copy_arm_refuses_another_file_put_at_a_claimed_stage_name() {
        for tracked in [false, true] {
            let _forced = hooks::force(Arm::Copy);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let stage = tmp.path().join(".stage");
            stdfs::write(&stage, "staged").unwrap();
            // Kept open, so the rival cannot be given the stage's inode.
            let _held = stdfs::File::open(&stage).unwrap();
            let rival = Rc::new(Cell::new(0));
            let swapped = at(Point::Publish, {
                let (stage, rival) = (stage.clone(), Rc::clone(&rival));
                move || {
                    rival.set(replace_by_rename(&stage, "rival")?);
                    Ok(())
                }
            });

            let error = publish_stage_file(&dir, tracked).unwrap_err();

            assert!(swapped.get(), "tracked {tracked}");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
            assert_eq!(ino(&stage), rival.get(), "tracked {tracked}");
            assert_eq!(
                snapshot(tmp.path()),
                tree(&[(".stage", "rival")]),
                "tracked {tracked}"
            );
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn the_copy_arm_refuses_a_symlink_put_at_the_stage_name() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        stdfs::write(&stage, "staged").unwrap();
        let swapped = at(Point::Publish, {
            let (stage, other) = (stage.clone(), tmp.path().join("other.txt"));
            move || {
                stdfs::write(other, "other")?;
                stdfs::remove_file(&stage)?;
                std::os::unix::fs::symlink("other.txt", &stage)
            }
        });

        let error = published(&dir, Path::new(".stage"), Path::new("out.txt")).unwrap_err();

        assert!(swapped.get());
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert_eq!(
            snapshot(tmp.path()),
            tree(&[(".stage", "-> other.txt"), ("other.txt", "other")])
        );
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn the_copy_arm_refuses_a_fifo_put_at_the_stage_name_without_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
        let (done, answer) = mpsc::channel();
        let root = tmp.path().to_path_buf();
        // On its own thread, so that a publish blocked on the FIFO fails the
        // test instead of hanging it.
        std::thread::spawn(move || {
            let _forced = hooks::force(Arm::Copy);
            let dir = open_at(&root);
            let swapped = at(Point::Publish, {
                let stage = root.join(".stage");
                move || {
                    stdfs::remove_file(&stage)?;
                    mkfifo(&stage)
                }
            });
            let result = published(&dir, Path::new(".stage"), Path::new("out.txt"));
            let _ = done.send((swapped.get(), result.map_err(|error| error.kind())));
        });

        let (swapped, result) = answer
            .recv_timeout(Duration::from_secs(30))
            .expect("the copy arm blocked on a FIFO at the stage name");

        assert!(swapped);
        assert_eq!(result, Err(io::ErrorKind::InvalidData));
        assert!(meta(&tmp.path().join(".stage")).file_type().is_fifo());
        assert!(absent(&tmp.path().join("out.txt")));
        assert_no_reserved(tmp.path());
    }

    /// Darwin's numbers, where `ENOTSUP` and `EOPNOTSUPP` differ.
    const DARWIN: fallback::Errnos = fallback::Errnos {
        inval: 22,
        nosys: 78,
        notsup: 45,
        opnotsupp: 102,
        perm: 1,
    };

    #[test]
    fn only_errnos_that_mean_unsupported_take_the_next_arm() {
        use fallback::{link_unsupported, native_unsupported};
        let platform_others = [
            libc::EEXIST,
            libc::EXDEV,
            libc::ENOTEMPTY,
            libc::EACCES,
            libc::EROFS,
            libc::ENOSPC,
            libc::EMLINK,
        ];
        let darwin_others = [17, 18, 66, 13, 30, 28, 31];
        for (name, errnos, others) in [
            ("platform", &fallback::PLATFORM, platform_others),
            ("darwin", &DARWIN, darwin_others),
        ] {
            for raw in [errnos.inval, errnos.nosys, errnos.notsup, errnos.opnotsupp] {
                assert!(native_unsupported(errnos, raw), "{name}: native {raw}");
            }
            for raw in [errnos.nosys, errnos.notsup, errnos.opnotsupp] {
                for regular in [true, false] {
                    assert!(
                        link_unsupported(errnos, Some(raw), regular),
                        "{name}: link {raw}, regular {regular}"
                    );
                }
            }
            assert!(link_unsupported(errnos, Some(errnos.perm), true), "{name}");
            assert!(
                !link_unsupported(errnos, Some(errnos.perm), false),
                "{name}"
            );
            assert!(!native_unsupported(errnos, errnos.perm), "{name}");
            for regular in [true, false] {
                assert!(
                    !link_unsupported(errnos, Some(errnos.inval), regular),
                    "{name}: EINVAL from a link is not unsupported"
                );
                assert!(!link_unsupported(errnos, None, regular), "{name}");
            }
            for raw in others {
                assert!(!native_unsupported(errnos, raw), "{name}: native {raw}");
                for regular in [true, false] {
                    assert!(
                        !link_unsupported(errnos, Some(raw), regular),
                        "{name}: link {raw}, regular {regular}"
                    );
                }
            }
        }
    }

    /// The files of the stage `stage_tree` builds, in the order the install
    /// places them.
    const STAGED: [(&str, &str); 4] = [
        ("a.txt", "alpha"),
        ("b.txt", "bravo"),
        ("sub/c.txt", "charlie"),
        ("sub/d.txt", "delta"),
    ];

    const STAGED_FILES: [&str; 4] = [STAGED[0].0, STAGED[1].0, STAGED[2].0, STAGED[3].0];

    /// A stage directory with files beside a subdirectory and inside it.
    fn stage_tree(stage: &Path) -> Vec<(String, String)> {
        stdfs::create_dir_all(stage.join("sub")).unwrap();
        for (rel, text) in STAGED {
            stdfs::write(stage.join(rel), text).unwrap();
        }
        snapshot(stage)
    }

    #[test]
    fn the_link_arm_installs_a_directory_and_removes_the_drained_stage() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        stdfs::create_dir(tmp.path().join("out")).unwrap();
        let stage = tmp.path().join(".stage");
        let staged = stage_tree(&stage);
        stdfs::set_permissions(stage.join("sub"), stdfs::Permissions::from_mode(0o750)).unwrap();
        let inodes: Vec<u64> = STAGED_FILES
            .iter()
            .map(|rel| ino(&stage.join(rel)))
            .collect();

        published(&dir, Path::new(".stage"), Path::new("out/tree")).unwrap();

        let dest = tmp.path().join("out/tree");
        assert_eq!(snapshot(&dest), staged);
        for (rel, inode) in STAGED_FILES.iter().zip(inodes) {
            let placed = dest.join(rel);
            assert_eq!((ino(&placed), nlink(&placed)), (inode, 1), "{rel}");
        }
        assert_eq!(mode(&dest.join("sub")), 0o750);
        assert!(absent(&stage));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_directory_install_keeps_a_directory_made_at_its_destination_first() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        let staged = stage_tree(&stage);
        let dest = tmp.path().join("tree");
        let theirs = Rc::new(Cell::new(0));
        let made = at(Point::Publish, {
            let (dest, theirs) = (dest.clone(), Rc::clone(&theirs));
            move || {
                stdfs::create_dir(&dest)?;
                theirs.set(stdfs::symlink_metadata(&dest)?.ino());
                Ok(())
            }
        });

        let error = published(&dir, Path::new(".stage"), Path::new("tree")).unwrap_err();

        assert!(made.get());
        assert_taken(&error);
        assert_eq!(
            taken_child(&error),
            None,
            "the destination itself was taken"
        );
        assert_eq!(ino(&dest), theirs.get());
        assert_eq!(snapshot(&dest), tree(&[]));
        assert_eq!(snapshot(&stage), staged);
        for rel in STAGED_FILES {
            assert_eq!(nlink(&stage.join(rel)), 1, "{rel}");
        }
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_directory_install_refuses_a_child_name_taken_while_it_runs_and_withdraws_what_it_placed() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        stdfs::create_dir(tmp.path().join("out")).unwrap();
        let stage = tmp.path().join(".stage");
        stage_tree(&stage);
        let dest = tmp.path().join("out/tree");
        let first = at(Point::InstallFile, || Ok(()));
        let second = at(Point::InstallFile, {
            let child = dest.join("b.txt");
            move || stdfs::write(child, "theirs")
        });

        let error = published(&dir, Path::new(".stage"), Path::new("out/tree")).unwrap_err();

        assert!(first.get() && second.get());
        assert_taken(&error);
        assert_eq!(taken_child(&error), Some(Path::new("out/tree/b.txt")));
        assert_eq!(snapshot(&dest), tree(&[("b.txt", "theirs")]));
        // `a.txt` was placed, which took its stage name, and then withdrawn;
        // the stage keeps every file that was not placed.
        assert_eq!(snapshot(&stage), unplaced(1));
        for rel in &STAGED_FILES[1..] {
            assert_eq!(nlink(&stage.join(rel)), 1, "{rel}");
        }
        assert_no_reserved(tmp.path());
    }

    /// What a stage built by `stage_tree` holds after an install that placed
    /// its first `placed` files: placing a file takes its stage name, and the
    /// directories stay.
    fn unplaced(placed: usize) -> Vec<(String, String)> {
        let mut left = vec![("sub", "/")];
        left.extend_from_slice(&STAGED[placed..]);
        tree(&left)
    }

    /// What another writer does to a directory install that is failing.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Interference {
        Nothing,
        AddsAFileInside,
        EditsAPlacedFile,
        ReplacesAPlacedFile,
        PutsADirectoryAtAPlacedFile,
        PutsADirectoryAfterTheLook,
        PutsAFileAfterTheLook,
    }

    /// Install the stage under `arm` with its last file failing while
    /// `interference` acts, and check what the rollback left: exactly
    /// `survivors` under the destination (nothing at all when empty), the
    /// stage holding the file that was never placed, and no private name.
    fn failed_install(arm: Arm, interference: Interference, survivors: &[(&str, &str)]) {
        let case = format!("{arm:?}, {interference:?}");
        let _forced = hooks::force(arm);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        stdfs::create_dir(tmp.path().join("out")).unwrap();
        let stage = tmp.path().join(".stage");
        stage_tree(&stage);
        let dest = tmp.path().join("out/tree");

        let placing: Vec<_> = (1..STAGED_FILES.len())
            .map(|_| at(Point::InstallFile, || Ok(())))
            .collect();
        let failing = at(Point::InstallFile, || Err(injected()));
        let foreign = Rc::new(Cell::new(None));
        let directory_at = |path: PathBuf| {
            move || {
                stdfs::remove_file(&path)?;
                stdfs::create_dir(&path)?;
                stdfs::write(path.join("child.txt"), "theirs")
            }
        };
        // Withdrawal runs from the last placed file back, so the first look
        // it takes is at `sub/c.txt`.
        let interfered = match interference {
            Interference::Nothing => None,
            Interference::AddsAFileInside => Some(at(Point::InstallFailed, {
                let theirs = dest.join("sub/theirs.txt");
                move || stdfs::write(theirs, "theirs")
            })),
            Interference::EditsAPlacedFile => Some(at(Point::InstallFailed, {
                let placed = dest.join("a.txt");
                move || {
                    stdfs::OpenOptions::new()
                        .append(true)
                        .open(placed)?
                        .write_all(b" and more")
                }
            })),
            Interference::ReplacesAPlacedFile => Some(at(Point::InstallFailed, {
                let placed = dest.join("b.txt");
                move || replace_by_rename(&placed, "theirs").map(drop)
            })),
            Interference::PutsADirectoryAtAPlacedFile => {
                Some(at(Point::InstallFailed, directory_at(dest.join("a.txt"))))
            }
            Interference::PutsADirectoryAfterTheLook => Some(at(
                Point::WithdrawLooked,
                directory_at(dest.join("sub/c.txt")),
            )),
            Interference::PutsAFileAfterTheLook => Some(at(Point::WithdrawLooked, {
                let (placed, foreign) = (dest.join("sub/c.txt"), Rc::clone(&foreign));
                move || {
                    foreign.set(Some(replace_by_rename(&placed, "theirs")?));
                    Ok(())
                }
            })),
        };

        let error = published(&dir, Path::new(".stage"), Path::new("out/tree")).unwrap_err();

        assert!(is_injected(&error), "{case}: {error}");
        assert!(
            placing.iter().all(|fired| fired.get()) && failing.get(),
            "{case}"
        );
        if let Some(interfered) = interfered {
            assert!(interfered.get(), "{case}: the other writer never acted");
        }
        if survivors.is_empty() {
            assert!(absent(&dest), "{case}: {:?}", snapshot(&dest));
        } else {
            assert_eq!(snapshot(&dest), tree(survivors), "{case}");
        }
        if let Some(inode) = foreign.get() {
            assert_eq!(ino(&dest.join("sub/c.txt")), inode, "{case}");
        }
        assert_eq!(snapshot(&stage), unplaced(STAGED.len() - 1), "{case}");
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_failed_install_withdraws_everything_it_placed_when_nothing_interferes() {
        for arm in [Arm::Link, Arm::Copy] {
            failed_install(arm, Interference::Nothing, &[]);
        }
    }

    #[test]
    fn a_failed_install_keeps_an_empty_directory_that_replaced_one_it_made() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let stage = tmp.path().join(".stage");
        stdfs::create_dir_all(stage.join("sub")).unwrap();
        stdfs::write(stage.join("a.txt"), "a").unwrap();
        let dest = tmp.path().join("tree");
        // The only file fails, so the rollback has two directories to
        // remove and no file.
        let failing = at(Point::InstallFile, || Err(injected()));
        let replaced = at(Point::InstallFailed, {
            let (placed, theirs) = (dest.join("sub"), dest.join("theirs"));
            move || {
                // Made while the placed directory still exists, so the
                // filesystem cannot give it the same inode number.
                stdfs::create_dir(&theirs)?;
                stdfs::remove_dir(&placed)?;
                stdfs::rename(&theirs, &placed)
            }
        });

        let error = publish(
            &dir,
            PrivateStage::claimed(Path::new(".stage")),
            Path::new("tree"),
        )
        .unwrap_err();

        assert!(failing.get() && replaced.get());
        assert!(is_injected(&error), "{error:?}");
        // An empty directory is all `rmdir` needs, so only the identity
        // check keeps one that is not the directory this install made.
        assert!(dest.join("sub").is_dir());
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_failed_install_keeps_a_file_another_writer_added_inside_a_placed_directory() {
        for arm in [Arm::Link, Arm::Copy] {
            failed_install(
                arm,
                Interference::AddsAFileInside,
                &[("sub", "/"), ("sub/theirs.txt", "theirs")],
            );
        }
    }

    #[test]
    fn a_failed_install_keeps_a_placed_file_edited_in_place() {
        for arm in [Arm::Link, Arm::Copy] {
            failed_install(
                arm,
                Interference::EditsAPlacedFile,
                &[("a.txt", "alpha and more")],
            );
        }
    }

    #[test]
    fn a_failed_install_keeps_a_file_that_replaced_a_placed_file() {
        for arm in [Arm::Link, Arm::Copy] {
            failed_install(
                arm,
                Interference::ReplacesAPlacedFile,
                &[("b.txt", "theirs")],
            );
        }
    }

    #[test]
    fn a_failed_install_keeps_a_directory_put_where_a_placed_file_was() {
        for arm in [Arm::Link, Arm::Copy] {
            failed_install(
                arm,
                Interference::PutsADirectoryAtAPlacedFile,
                &[("a.txt", "/"), ("a.txt/child.txt", "theirs")],
            );
        }
    }

    #[test]
    fn a_failed_install_keeps_a_directory_swapped_in_between_its_look_and_its_take() {
        for arm in [Arm::Link, Arm::Copy] {
            failed_install(
                arm,
                Interference::PutsADirectoryAfterTheLook,
                &[
                    ("sub", "/"),
                    ("sub/c.txt", "/"),
                    ("sub/c.txt/child.txt", "theirs"),
                ],
            );
        }
    }

    #[test]
    fn a_failed_install_puts_back_a_file_swapped_in_between_its_look_and_its_take() {
        failed_install(
            Arm::Link,
            Interference::PutsAFileAfterTheLook,
            &[("sub", "/"), ("sub/c.txt", "theirs")],
        );
    }

    /// A placed file another writer rewrote in place, to the same length,
    /// with its modification time set back: only the change time, which no
    /// program can set back, tells the withdrawal it is not the file placed.
    #[test]
    fn a_withdrawal_keeps_a_file_rewritten_with_its_modification_time_set_back() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let out = tmp.path().join("out.txt");
        stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
        let placed = publish_tracked(
            &dir,
            PrivateStage::claimed(Path::new(".stage")),
            Path::new("out.txt"),
        )
        .unwrap();
        let placed_meta = meta(&out);
        let changed = |meta: &stdfs::Metadata| (meta.ctime(), meta.ctime_nsec());
        // The change time can tick more coarsely than writes come.
        let mut rewrites = 0;
        loop {
            stdfs::write(&out, "THEIRS").unwrap();
            if changed(&meta(&out)) != changed(&placed_meta) {
                break;
            }
            rewrites += 1;
            assert!(rewrites < 500, "the change time never moved");
            std::thread::sleep(Duration::from_millis(10));
        }
        stdfs::File::options()
            .write(true)
            .open(&out)
            .unwrap()
            .set_modified(placed_meta.modified().unwrap())
            .unwrap();
        let rewritten = meta(&out);
        assert_eq!(
            (
                rewritten.ino(),
                rewritten.len(),
                rewritten.modified().unwrap()
            ),
            (
                placed_meta.ino(),
                placed_meta.len(),
                placed_meta.modified().unwrap()
            )
        );

        placed.withdraw(&dir);

        assert_eq!(snapshot(tmp.path()), tree(&[("out.txt", "THEIRS")]));
    }

    /// A source file in `notes/` and a free destination name in `out/`, so a
    /// move's private names land in one folder and its link probe in the
    /// other.
    fn two_folders(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let (from, to) = (tmp.path().join("notes/a.txt"), tmp.path().join("out/b.txt"));
        stdfs::create_dir(tmp.path().join("notes")).unwrap();
        stdfs::create_dir(tmp.path().join("out")).unwrap();
        stdfs::write(&from, "mine").unwrap();
        (from, to)
    }

    fn move_notes(dir: &Dir) -> Result<(), MoveError> {
        move_entry(dir, Path::new("notes/a.txt"), Path::new("out/b.txt"))
    }

    #[test]
    fn a_file_move_without_the_native_call_keeps_the_inode_and_leaves_one_link() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        let inode = ino(&from);

        move_notes(&dir).unwrap();

        assert_eq!(read(&to), "mine");
        assert_eq!((ino(&to), nlink(&to)), (inode, 1));
        assert!(absent(&from));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_file_move_whose_destination_is_taken_after_its_look_hands_back_the_detached_source() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        let inode = ino(&from);
        let taken = at(Point::MoveChecked, {
            let to = to.clone();
            move || stdfs::write(to, "theirs")
        });

        let error = move_notes(&dir).unwrap_err();

        assert!(taken.get());
        assert!(
            matches!(&error.refusal, Refusal::Io(error) if error.kind() == io::ErrorKind::AlreadyExists),
            "{error:?}"
        );
        let hidden = error.detached.expect("the source was taken aside");
        assert_eq!(hidden.parent(), Some(Path::new("notes")));
        assert!(hidden
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".chan-write-new-"));
        assert!(absent(&from));
        assert_eq!(ino(&tmp.path().join(&hidden)), inode);
        assert_eq!(read(&to), "theirs");

        publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap();

        assert_eq!(read(&from), "mine");
        assert_eq!((ino(&from), nlink(&from)), (inode, 1));
        assert_eq!(read(&to), "theirs");
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_file_move_leaves_a_directory_swapped_in_after_the_probe_where_it_is() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        let swapped = at(Point::MoveProbed, {
            let from = from.clone();
            move || {
                stdfs::remove_file(&from)?;
                stdfs::create_dir(&from)?;
                stdfs::write(from.join("child.txt"), "theirs")
            }
        });

        let error = move_notes(&dir).unwrap_err();

        assert!(swapped.get());
        assert!(
            matches!(&error.refusal, Refusal::Io(error) if error.kind() == io::ErrorKind::NotADirectory),
            "{error:?}"
        );
        assert!(error.detached.is_none(), "{error:?}");
        assert_eq!(
            snapshot(&from),
            tree(&[("child.txt", "theirs")]),
            "the directory stays at the source"
        );
        assert!(absent(&to));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_file_move_leaves_a_directory_swapped_in_before_the_probe_where_it_is() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        let swapped = at(Point::MoveChecked, {
            let from = from.clone();
            move || {
                stdfs::remove_file(&from)?;
                stdfs::create_dir(&from)?;
                stdfs::write(from.join("child.txt"), "theirs")
            }
        });

        let error = move_notes(&dir).unwrap_err();

        assert!(swapped.get());
        // A link of a directory is refused like a link on a filesystem
        // without links; the answer must not blame the filesystem.
        assert!(
            matches!(
                &error.refusal,
                Refusal::Io(error) if error.to_string().contains("replaced while it was being moved")
            ),
            "{error:?}"
        );
        assert!(error.detached.is_none(), "{error:?}");
        assert_eq!(snapshot(&from), tree(&[("child.txt", "theirs")]));
        assert!(absent(&to));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_symlink_or_fifo_swapped_in_after_the_probe_is_refused_as_special_and_handed_back() {
        for fifo in [false, true] {
            let _forced = hooks::force(Arm::Link);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let (from, to) = two_folders(&tmp);
            let swapped = at(Point::MoveProbed, {
                let from = from.clone();
                move || {
                    stdfs::remove_file(&from)?;
                    if fifo {
                        mkfifo(&from)
                    } else {
                        std::os::unix::fs::symlink("target.txt", &from)
                    }
                }
            });

            let error = move_notes(&dir).unwrap_err();

            assert!(swapped.get(), "fifo {fifo}");
            assert!(
                matches!(error.refusal, Refusal::Special),
                "fifo {fifo}: {error:?}"
            );
            let hidden = error.detached.expect("the special file was taken aside");
            let hidden_path = tmp.path().join(&hidden);
            let special = ino(&hidden_path);
            assert!(absent(&from) && absent(&to), "fifo {fifo}");

            publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap();

            let back = meta(&from);
            if fifo {
                assert!(back.file_type().is_fifo());
            } else {
                assert!(back.file_type().is_symlink());
                assert_eq!(stdfs::read_link(&from).unwrap(), Path::new("target.txt"));
            }
            assert_eq!(back.ino(), special, "fifo {fifo}");
            assert!(absent(&hidden_path) && absent(&to), "fifo {fifo}");
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn a_symlink_swapped_in_before_the_probe_is_refused_with_the_source_untouched() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        let swapped = at(Point::MoveChecked, {
            let from = from.clone();
            move || {
                stdfs::remove_file(&from)?;
                std::os::unix::fs::symlink("target.txt", &from)
            }
        });

        let error = move_notes(&dir).unwrap_err();

        assert!(swapped.get());
        assert!(matches!(error.refusal, Refusal::Special), "{error:?}");
        assert!(error.detached.is_none(), "{error:?}");
        assert_eq!(stdfs::read_link(&from).unwrap(), Path::new("target.txt"));
        assert!(absent(&to));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_file_move_whose_source_is_removed_after_the_probe_is_not_found() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        let removed = at(Point::MoveProbed, {
            let from = from.clone();
            move || stdfs::remove_file(from)
        });

        let error = move_notes(&dir).unwrap_err();

        assert!(removed.get());
        assert!(
            matches!(&error.refusal, Refusal::Io(error) if error.kind() == io::ErrorKind::NotFound),
            "{error:?}"
        );
        assert!(error.detached.is_none(), "{error:?}");
        assert!(absent(&to));
        assert_eq!(snapshot(tmp.path()), tree(&[("notes", "/"), ("out", "/")]));
    }

    #[test]
    fn a_file_with_no_permission_bits_moves_without_the_native_call() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        stdfs::set_permissions(&from, stdfs::Permissions::from_mode(0o000)).unwrap();
        let inode = ino(&from);

        let moved = move_notes(&dir);

        let landed = stdfs::symlink_metadata(&to).map(|meta| (meta.ino(), meta.mode() & 0o7777));
        // Readable again wherever it is, so the checks below and the
        // tempdir's removal can open it.
        for (_, kind, path) in entries(tmp.path()) {
            if kind.is_file() {
                stdfs::set_permissions(path, stdfs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        moved.unwrap();
        assert_eq!(landed.unwrap(), (inode, 0o000));
        assert_eq!(read(&to), "mine");
        assert!(absent(&from));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_writer_holding_the_source_open_writes_the_moved_file() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = two_folders(&tmp);
        let mut held = stdfs::OpenOptions::new().append(true).open(&from).unwrap();

        move_notes(&dir).unwrap();
        held.write_all(b" and after").unwrap();
        drop(held);

        assert_eq!(read(&to), "mine and after");
        assert!(absent(&from));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn of_two_moves_of_one_source_exactly_one_takes_it() {
        for round in 0..50 {
            let tmp = tempfile::tempdir().unwrap();
            let from = tmp.path().join("a.txt");
            stdfs::write(&from, "mine").unwrap();
            let inode = ino(&from);
            let barrier = Barrier::new(2);
            let results: Vec<Result<(), MoveError>> = std::thread::scope(|scope| {
                let racers: Vec<_> = (0..2)
                    .map(|i| {
                        let (barrier, root) = (&barrier, tmp.path());
                        scope.spawn(move || {
                            let _forced = hooks::force(Arm::Link);
                            let dir = open_at(root);
                            let to = format!("dst-{i}.txt");
                            barrier.wait();
                            move_entry(&dir, Path::new("a.txt"), Path::new(&to))
                        })
                    })
                    .collect();
                racers
                    .into_iter()
                    .map(|racer| racer.join().unwrap())
                    .collect()
            });

            let winners: Vec<usize> = (0..2).filter(|&i| results[i].is_ok()).collect();
            assert_eq!(winners.len(), 1, "round {round}: {results:?}");
            let (winner, loser) = (winners[0], 1 - winners[0]);
            let error = results[loser].as_ref().unwrap_err();
            assert!(
                matches!(error.refusal, Refusal::Io(_)) && error.detached.is_none(),
                "round {round}: {error:?}"
            );
            let dst = tmp.path().join(format!("dst-{winner}.txt"));
            assert_eq!(read(&dst), "mine", "round {round}");
            assert_eq!((ino(&dst), nlink(&dst)), (inode, 1), "round {round}");
            assert!(
                absent(&tmp.path().join(format!("dst-{loser}.txt"))),
                "round {round}"
            );
            assert!(absent(&from), "round {round}");
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn without_hard_links_a_live_file_is_neither_moved_nor_moved_aside() {
        let _forced = hooks::force(Arm::Copy);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, _) = two_folders(&tmp);
        let inode = ino(&from);
        let before = snapshot(tmp.path());

        let error = move_notes(&dir).unwrap_err();
        assert!(matches!(error.refusal, Refusal::Unsupported), "{error:?}");
        assert!(error.detached.is_none(), "{error:?}");
        assert_eq!(snapshot(tmp.path()), before);
        assert_eq!(ino(&from), inode);
        assert_no_reserved(tmp.path());

        let error = move_aside(&dir, Path::new("notes/a.txt")).unwrap_err();
        assert!(matches!(error.refusal, Refusal::Unsupported), "{error:?}");
        assert!(error.detached.is_none(), "{error:?}");
        assert_eq!(snapshot(tmp.path()), before);
        assert_eq!(ino(&from), inode);
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn without_hard_links_publish_inode_keeps_a_file_hidden_and_remakes_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, _) = two_folders(&tmp);
        let inode = ino(&from);
        let hidden = {
            let _forced = hooks::force(Arm::Link);
            move_aside(&dir, Path::new("notes/a.txt")).unwrap()
        };
        let link = tmp.path().join("notes/.aside-link");
        std::os::unix::fs::symlink("a-target.txt", &link).unwrap();

        {
            let _forced = hooks::force(Arm::Copy);
            let error = publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{error}");
            assert_eq!(ino(&tmp.path().join(&hidden)), inode);
            assert_eq!(read(&tmp.path().join(&hidden)), "mine");
            assert!(absent(&from));

            publish_inode(
                &dir,
                Path::new("notes/.aside-link"),
                Path::new("notes/link"),
            )
            .unwrap();
            assert_eq!(
                stdfs::read_link(tmp.path().join("notes/link")).unwrap(),
                Path::new("a-target.txt")
            );
            assert!(absent(&link));
        }

        publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap();
        assert_eq!(ino(&from), inode);
        assert_no_reserved(tmp.path());
    }

    /// Make the next hard link the fallback attempts answer `EPERM`, as
    /// sshfs answers a link onto a taken name, once `before` has run.
    fn link_answers_eperm(before: impl FnOnce() -> io::Result<()> + 'static) -> Rc<Cell<bool>> {
        at(Point::Link, move || {
            before()?;
            Err(io::Error::from_raw_os_error(libc::EPERM))
        })
    }

    /// `EPERM` from a link is a taken name when the name exists; with the
    /// name free it is a filesystem without hard links, and the copy arm
    /// publishes.
    #[test]
    fn a_published_file_whose_link_is_refused_with_eperm_over_a_taken_name_is_taken() {
        for taken in [false, true] {
            let _forced = hooks::force(Arm::Link);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            stdfs::write(tmp.path().join(".stage"), "staged").unwrap();
            let refused = link_answers_eperm({
                let out = tmp.path().join("out.txt");
                move || {
                    if taken {
                        stdfs::write(out, "theirs")?;
                    }
                    Ok(())
                }
            });

            let result = published(&dir, Path::new(".stage"), Path::new("out.txt"));

            assert!(refused.get(), "taken {taken}");
            if taken {
                assert_taken(&result.unwrap_err());
                assert_eq!(
                    snapshot(tmp.path()),
                    tree(&[(".stage", "staged"), ("out.txt", "theirs")])
                );
            } else {
                result.unwrap();
                assert_eq!(snapshot(tmp.path()), tree(&[("out.txt", "staged")]));
            }
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn publish_inode_answers_a_link_refused_with_eperm_over_a_taken_name_as_taken() {
        for taken in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let (from, _) = two_folders(&tmp);
            let inode = ino(&from);
            let _forced = hooks::force(Arm::Link);
            let hidden = move_aside(&dir, Path::new("notes/a.txt")).unwrap();
            let refused = link_answers_eperm({
                let from = from.clone();
                move || {
                    if taken {
                        stdfs::write(from, "theirs")?;
                    }
                    Ok(())
                }
            });

            let error = publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap_err();

            assert!(refused.get(), "taken {taken}");
            if taken {
                assert_taken(&error);
                assert_eq!(read(&from), "theirs");
            } else {
                assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{error}");
                assert!(absent(&from));
            }
            assert_eq!(read(&tmp.path().join(&hidden)), "mine", "taken {taken}");
            assert_eq!(ino(&tmp.path().join(&hidden)), inode, "taken {taken}");
        }
    }

    #[test]
    fn a_file_move_whose_link_is_refused_with_eperm_over_a_taken_name_is_taken() {
        for taken in [false, true] {
            let _forced = hooks::force(Arm::Link);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let (from, to) = two_folders(&tmp);
            let inode = ino(&from);
            // The detach's link probe of the source links as usual.
            let probed = at(Point::Link, || Ok(()));
            let refused = link_answers_eperm({
                let to = to.clone();
                move || {
                    if taken {
                        stdfs::write(to, "theirs")?;
                    }
                    Ok(())
                }
            });

            let error = move_notes(&dir).unwrap_err();

            assert!(probed.get() && refused.get(), "taken {taken}");
            match &error.refusal {
                Refusal::Io(error) if taken => assert_taken(error),
                Refusal::Io(error) => assert_eq!(error.raw_os_error(), Some(libc::EPERM)),
                other => panic!("taken {taken}: {other:?}"),
            }
            let hidden = error.detached.expect("the source was taken aside");
            assert_eq!(ino(&tmp.path().join(&hidden)), inode, "taken {taken}");
            if taken {
                assert_eq!(read(&to), "theirs");
            } else {
                assert!(absent(&to));
            }
            publish_inode(&dir, &hidden, Path::new("notes/a.txt")).unwrap();
            assert_eq!((ino(&from), read(&from)), (inode, "mine".to_string()));
            assert_no_reserved(tmp.path());
        }
    }

    fn directory_source(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let (from, to) = (tmp.path().join("src"), tmp.path().join("dst"));
        stdfs::create_dir(&from).unwrap();
        stdfs::write(from.join("inner.txt"), "inner").unwrap();
        (from, to)
    }

    #[test]
    fn a_directory_moves_without_the_native_call() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = directory_source(&tmp);
        let inode = ino(&from);

        move_entry(&dir, Path::new("src"), Path::new("dst")).unwrap();

        assert_eq!(ino(&to), inode);
        assert_eq!(snapshot(&to), tree(&[("inner.txt", "inner")]));
        assert!(absent(&from));
        assert_no_reserved(tmp.path());
    }

    #[test]
    fn a_directory_move_keeps_a_file_or_a_full_directory_made_at_its_destination_in_the_window() {
        for full in [false, true] {
            let _forced = hooks::force(Arm::Link);
            let tmp = tempfile::tempdir().unwrap();
            let dir = open(&tmp);
            let (from, to) = directory_source(&tmp);
            let made = at(Point::DirWindow, {
                let to = to.clone();
                move || {
                    if full {
                        stdfs::create_dir(&to)?;
                        stdfs::write(to.join("theirs.txt"), "theirs")
                    } else {
                        stdfs::write(&to, "theirs")
                    }
                }
            });

            let error = move_entry(&dir, Path::new("src"), Path::new("dst")).unwrap_err();

            assert!(made.get(), "full {full}");
            // The kernel's own refusal is answered as a taken destination,
            // as the native arm answers it.
            assert!(
                matches!(
                    &error.refusal,
                    Refusal::Io(error) if error.kind() == io::ErrorKind::AlreadyExists
                ),
                "full {full}: {error:?}"
            );
            assert!(error.detached.is_none(), "full {full}: {error:?}");
            if full {
                assert_eq!(snapshot(&to), tree(&[("theirs.txt", "theirs")]));
            } else {
                assert_eq!(read(&to), "theirs");
            }
            assert_eq!(
                snapshot(&from),
                tree(&[("inner.txt", "inner")]),
                "full {full}"
            );
            assert_no_reserved(tmp.path());
        }
    }

    #[test]
    fn a_directory_move_refuses_a_source_that_became_a_file_in_the_window() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = directory_source(&tmp);
        let swapped = at(Point::DirWindow, {
            let from = from.clone();
            move || {
                stdfs::remove_dir_all(&from)?;
                stdfs::write(&from, "theirs")
            }
        });

        let error = move_entry(&dir, Path::new("src"), Path::new("dst")).unwrap_err();

        assert!(swapped.get());
        assert!(matches!(error.refusal, Refusal::Io(_)), "{error:?}");
        assert!(error.detached.is_none(), "{error:?}");
        assert_eq!(read(&from), "theirs");
        assert!(absent(&to));
        assert_no_reserved(tmp.path());
    }

    /// The documented limit of a directory move without the native call,
    /// pinned so the module text cannot drift from it: an empty directory
    /// another program makes at the destination inside the window is
    /// replaced.
    #[test]
    fn a_directory_move_replaces_an_empty_directory_made_at_its_destination_in_the_window() {
        let _forced = hooks::force(Arm::Link);
        let tmp = tempfile::tempdir().unwrap();
        let dir = open(&tmp);
        let (from, to) = directory_source(&tmp);
        let inode = ino(&from);
        let made = at(Point::DirWindow, {
            let to = to.clone();
            move || stdfs::create_dir(to)
        });

        move_entry(&dir, Path::new("src"), Path::new("dst")).unwrap();

        assert!(made.get());
        assert_eq!(ino(&to), inode);
        assert_eq!(snapshot(&to), tree(&[("inner.txt", "inner")]));
        assert!(absent(&from));
    }

    /// A second directory move to the same free destination waits for the
    /// first and then sees it taken.
    #[test]
    fn two_directory_moves_to_one_destination_take_turns() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, text) in [("first", "one"), ("second", "two")] {
            stdfs::create_dir(tmp.path().join(name)).unwrap();
            stdfs::write(tmp.path().join(name).join("inner.txt"), text).unwrap();
        }
        let second_done = Arc::new(AtomicBool::new(false));
        let (start_tx, start_rx) = mpsc::channel::<()>();
        let second = {
            let (root, second_done) = (tmp.path().to_path_buf(), Arc::clone(&second_done));
            std::thread::spawn(move || {
                let _forced = hooks::force(Arm::Link);
                let dir = open_at(&root);
                start_rx.recv().unwrap();
                let result = move_entry(&dir, Path::new("second"), Path::new("dst"));
                second_done.store(true, Ordering::SeqCst);
                result
            })
        };

        let _forced = hooks::force(Arm::Link);
        let done_inside_window = Rc::new(Cell::new(None));
        let window = at(Point::DirWindow, {
            let done_inside_window = Rc::clone(&done_inside_window);
            move || {
                // This move holds the window with the destination checked
                // free; the other is let go into it and has to wait.
                start_tx.send(()).map_err(io::Error::other)?;
                std::thread::sleep(Duration::from_millis(200));
                done_inside_window.set(Some(second_done.load(Ordering::SeqCst)));
                Ok(())
            }
        });
        let dir = open(&tmp);
        let first = move_entry(&dir, Path::new("first"), Path::new("dst"));
        let second = second.join().unwrap();

        first.unwrap();
        assert!(window.get());
        assert_eq!(
            done_inside_window.get(),
            Some(false),
            "the second move must wait while the first holds the window"
        );
        let error = second.unwrap_err();
        assert!(
            matches!(&error.refusal, Refusal::Io(error) if error.kind() == io::ErrorKind::AlreadyExists),
            "{error:?}"
        );
        assert!(error.detached.is_none(), "{error:?}");
        assert_eq!(
            snapshot(tmp.path()),
            tree(&[
                ("dst", "/"),
                ("dst/inner.txt", "one"),
                ("second", "/"),
                ("second/inner.txt", "two"),
            ])
        );
    }
}
