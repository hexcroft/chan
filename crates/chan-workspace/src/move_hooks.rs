//! Test seam of a move: named points, fed observations and a forced class.
//!
//! A move is made of steps a test must be able to see, fail and stand in
//! for, on a host whose volume may be none the move's rules name. Three
//! tools do that, each keyed by a root, so that tests that run at once in
//! one process do not meet:
//!
//! - A [`Point`] is reached just before the step it names, with the root it
//!   is under and the root-relative path it is about ([`Reached`]). An
//!   observer ([`observe`]) is called on the step's own thread and may
//!   block; an error it answers is that step's failure. [`fail_at`] arms one
//!   such error and [`log`] records what was reached. The stages of every
//!   store's durable operations
//!   ([`stages`](crate::sidecar_store::stages)) are forwarded as
//!   [`Point::Store`], the store's root their scope.
//! - A feed replaces one raw observation ahead of the code that judges it:
//!   [`feed_domain`] is what a read of the volume at one path answers.
//! - [`force_class`] answers in the classifier's place for one root, and
//!   while it forces the stable arm every read under that root of a
//!   filesystem the rules do not name answers one they do, every other
//!   field the volume's own. [`volume`] is how a test of a move picks
//!   between that and a real volume.
//!
//! Each tool is held by a guard and ends when the guard drops. Compiled for
//! this crate's tests and for downstream builds that enable `test-hooks`; a
//! build without the feature has none of it, and names none of it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use crate::move_volume::{classify_walks, label, read_domain, same_domain, Classified};
use crate::sidecar_store::stages::{self, Stage};
use crate::{MoveArm, RawDomain};

/// The environment variable that names the filesystem a move test runs on,
/// read by [`volume`]: `btrfs`, `ext4`, `apfs` or `ntfs`.
pub const VOLUME_ENV: &str = "CHAN_TEST_MOVE_VOLUME";

/// A named point of a move, reached just before the step it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Point {
    /// A stage of a durable operation of a store, its scope the store's root
    /// and its item the store-relative path the stage is named with.
    Store(Stage),
    /// A read of where an entry lives, its scope the workspace root and its
    /// item the entry's root-relative path, the empty string for the root.
    DomainRead,
}

/// One reach of a point: the root it is under, as that root was given to
/// what reached it, the path under that root it is about, and the point.
pub struct Reached<'a> {
    pub scope: &'a Path,
    pub item: &'a str,
    pub point: Point,
}

type Observer = Arc<dyn Fn(&Reached<'_>) -> io::Result<()> + Send + Sync>;

static OBSERVERS: LazyLock<Mutex<Vec<(u64, Observer)>>> = LazyLock::new(Default::default);
static FEEDS: LazyLock<Mutex<Vec<(u64, Feed)>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A lock a panicking test may have poisoned still guards whole values.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Unregisters its observer when dropped.
#[must_use = "the observer is unregistered when the guard drops"]
pub struct Observing {
    id: u64,
    _stages: stages::Observing,
}

impl Drop for Observing {
    fn drop(&mut self) {
        lock(&OBSERVERS).retain(|(id, _)| *id != self.id);
    }
}

/// Call `observer` at every point any move reaches, and at every stage of
/// every store's durable operations as [`Point::Store`], until the guard
/// drops. Every observer sees every root's points, so one that acts must
/// first compare [`Reached::scope`] with its own root.
pub fn observe(
    observer: impl Fn(&Reached<'_>) -> io::Result<()> + Send + Sync + 'static,
) -> Observing {
    let observer: Observer = Arc::new(observer);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    lock(&OBSERVERS).push((id, Arc::clone(&observer)));
    let forwarded = stages::observe(move |root, rel, stage| {
        observer(&Reached {
            scope: root,
            item: rel,
            point: Point::Store(stage),
        })
    });
    Observing {
        id,
        _stages: forwarded,
    }
}

/// Whether `item` is `top` or lies under it by whole components. The empty
/// `top` is the scope itself, which every item lies under.
fn lies_under(item: &str, top: &str) -> bool {
    top.is_empty()
        || item
            .strip_prefix(top)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Fail one step: the `nth` reach, counted from one, of `point` under
/// `scope` whose item is `item` or lies under it by whole components
/// answers an error, and no other reach does. A reach under another scope,
/// of another point or of an item beside `item` is not counted. The error is
/// of kind `Other` and names the point and the item.
pub fn fail_at(scope: &Path, item: &str, point: Point, nth: usize) -> Observing {
    let (scope, item) = (scope.to_path_buf(), item.to_string());
    let reaches = AtomicUsize::new(0);
    observe(move |reached| {
        if reached.scope != scope || reached.point != point || !lies_under(reached.item, &item) {
            return Ok(());
        }
        if reaches.fetch_add(1, Ordering::SeqCst) + 1 != nth {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "a test failed {point:?} at `{}` under {}",
            reached.item,
            scope.display()
        )))
    })
}

/// What was reached under some scopes since [`log`] was called.
pub struct Log {
    entries: Arc<Mutex<Vec<(Point, String)>>>,
    _observing: Observing,
}

impl Log {
    /// Every point reached so far, in sequence, each with its item.
    pub fn entries(&self) -> Vec<(Point, String)> {
        lock(&self.entries).clone()
    }
}

/// Record every point reached under any of `scopes`, each a workspace root
/// or a store's root as it was given to what reaches the points, until the
/// value drops.
pub fn log(scopes: &[&Path]) -> Log {
    let scopes: Vec<PathBuf> = scopes.iter().map(|scope| scope.to_path_buf()).collect();
    let entries = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&entries);
    let observing = observe(move |reached| {
        if scopes.iter().any(|scope| scope == reached.scope) {
            lock(&seen).push((reached.point, reached.item.to_string()));
        }
        Ok(())
    });
    Log {
        entries,
        _observing: observing,
    }
}

/// What a test put in the place of something a move reads or decides.
enum Feed {
    /// The class of the moves under `root`: of the one whose source is
    /// `item`, or of every one where `item` is none.
    Class {
        root: PathBuf,
        item: Option<String>,
        arm: MoveArm,
    },
    /// What a read of where `rel` lives answers under `root`.
    Domain {
        root: PathBuf,
        rel: String,
        domain: RawDomain,
    },
}

/// Ends what it stands for when dropped: a fed observation or a forced
/// class.
#[must_use = "the feed ends when the guard drops"]
pub struct Fed(Option<u64>);

impl Drop for Fed {
    fn drop(&mut self) {
        if let Some(fed) = self.0 {
            lock(&FEEDS).retain(|(id, _)| *id != fed);
        }
    }
}

fn feed(feed: Feed) -> Fed {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    lock(&FEEDS).push((id, feed));
    Fed(Some(id))
}

/// Answer `arm` in the classifier's place for the move whose source is
/// `item` under the workspace root `root`, or for every move under it where
/// `item` is none, until the guard drops. Only an answer the classifier
/// reached by judging its reads is replaced: a walk that met a link or
/// anything but a folder, a source that is a link or a special file, a
/// cross-device refusal and every error are answered as they are.
///
/// While a guard forcing [`MoveArm::Stable`] lives, every read under `root`
/// of a filesystem with no name in a move record answers a named one in its
/// place: on Linux the magic number of ext4, on macOS local `apfs`, on
/// Windows `NTFS`. Every other field of the read stays the volume's own. A
/// fed read ([`feed_domain`]) is answered as fed. A class forced for one
/// `item` still renames every read under `root`, the reads of its other
/// items included: a test that wants another item of that root judged on
/// the volume as it is feeds that item's reads.
pub fn force_class(root: &Path, item: Option<&str>, arm: MoveArm) -> Fed {
    feed(Feed::Class {
        root: root.to_path_buf(),
        item: item.map(str::to_string),
        arm,
    })
}

/// Answer `domain` for every read of where `rel` lives under the workspace
/// root `root`, the empty `rel` being the root itself, until the guard
/// drops. The read's point is reached first, so an observer can still fail
/// it; the handle is not read.
pub fn feed_domain(root: &Path, rel: &str, domain: RawDomain) -> Fed {
    feed(Feed::Domain {
        root: root.to_path_buf(),
        rel: rel.to_string(),
        domain,
    })
}

/// How a test of a move picks the volume it runs on, for the fixture whose
/// workspace root is `root`.
///
/// With [`VOLUME_ENV`] unset the test runs on whatever holds the fixture,
/// with the stable arm forced ([`force_class`] for every move under
/// `root`): the guard answered holds it. The fixture's root must then
/// answer what any volume must for two of its reads to count as one domain
/// (on Linux a mount id and a filesystem id that is not zero); a host that
/// does not is a panic that names the host and the read. `forced` is
/// printed on stderr.
///
/// With [`VOLUME_ENV`] set to `btrfs`, `ext4`, `apfs` or `ntfs` nothing is
/// forced or relabelled. The fixture's root must then be on that filesystem,
/// and a move between two names of the root must classify as stable by the
/// root's own unforced read; anything else is a panic.
pub fn volume(root: &Path) -> Fed {
    let dir = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())
        .unwrap_or_else(|error| panic!("opening the fixture root {}: {error}", root.display()));
    let read = read_domain(&dir).unwrap_or_else(|error| {
        panic!(
            "reading the volume of the fixture root {}: {error}",
            root.display()
        )
    });
    match std::env::var(VOLUME_ENV) {
        Err(std::env::VarError::NotPresent) => {
            let forced = force_class(root, None, MoveArm::Stable);
            let answered = relabelled(root, read.clone());
            assert!(
                same_domain(&answered, &answered),
                "{} cannot run a forced move test: the fixture root {} reads {read:?}, which \
                 lacks an identity two reads of one volume are matched by",
                host(),
                root.display()
            );
            eprintln!("forced");
            forced
        }
        Ok(named) => {
            assert!(
                matches!(named.as_str(), "btrfs" | "ext4" | "apfs" | "ntfs"),
                "{VOLUME_ENV} is {named:?}: it names btrfs, ext4, apfs or ntfs"
            );
            assert_eq!(
                label(&read),
                Some(named.as_str()),
                "{VOLUME_ENV} is {named}, and on {} the fixture root {} reads {read:?}",
                host(),
                root.display()
            );
            // A move between two names of the root, judged by the root's own
            // unforced read.
            let ends = std::slice::from_ref(&read);
            assert_eq!(
                classify_walks(&read, ends, ends),
                Classified::Stable,
                "{VOLUME_ENV} is {named}, and on {} a move inside the fixture root {} is not \
                 stable by its own read, {read:?}",
                host(),
                root.display()
            );
            Fed(None)
        }
        Err(error) => panic!("{VOLUME_ENV} cannot be read: {error}"),
    }
}

/// The host, for a message: its system, and its kernel's release where the
/// system publishes one as a file.
fn host() -> String {
    match std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        Ok(release) => format!("{} {}", std::env::consts::OS, release.trim()),
        Err(_) => std::env::consts::OS.to_string(),
    }
}

/// Reach `point` for `item` under `scope`: every observer is called, outside
/// the registry's lock so that one may block, and the first error is the
/// step's failure.
pub(crate) fn reach_at(scope: &Path, item: &str, point: Point) -> io::Result<()> {
    let observers: Vec<Observer> = lock(&OBSERVERS)
        .iter()
        .map(|(_, observer)| Arc::clone(observer))
        .collect();
    let reached = Reached { scope, item, point };
    let mut answer = Ok(());
    for observer in observers {
        let answered = observer(&reached);
        if answer.is_ok() {
            answer = answered;
        }
    }
    answer
}

/// The arm forced for the move whose source is `item` under `root`, the
/// newest feed that covers it deciding.
pub(crate) fn forced_class(root: &Path, item: &str) -> Option<MoveArm> {
    lock(&FEEDS).iter().rev().find_map(|(_, feed)| match feed {
        Feed::Class {
            root: fed,
            item: of,
            arm,
        } if fed == root && of.as_deref().is_none_or(|of| of == item) => Some(*arm),
        _ => None,
    })
}

/// The domain fed for `rel` under `root`, the newest feed deciding.
pub(crate) fn fed_domain(root: &Path, rel: &str) -> Option<RawDomain> {
    lock(&FEEDS).iter().rev().find_map(|(_, feed)| match feed {
        Feed::Domain {
            root: fed,
            rel: of,
            domain,
        } if fed == root && of == rel => Some(domain.clone()),
        _ => None,
    })
}

/// `read`, a read made under `root`, as a forced stable class has it
/// answered ([`force_class`]): a filesystem with no name in a move record
/// becomes one with a name, and nothing else changes. With no such class
/// forced under `root` it is `read`.
pub(crate) fn relabelled(root: &Path, read: RawDomain) -> RawDomain {
    let forced = lock(&FEEDS).iter().any(|(_, feed)| {
        matches!(feed, Feed::Class { root: fed, arm: MoveArm::Stable, .. } if fed == root)
    });
    if !forced || label(&read).is_some() {
        return read;
    }
    match read {
        RawDomain::Linux {
            fsid,
            mount_id,
            subvol,
            dev,
            ino,
            ..
        } => RawDomain::Linux {
            magic: 0xEF53,
            fsid,
            mount_id,
            subvol,
            dev,
            ino,
        },
        RawDomain::Mac {
            dev,
            ino,
            volume_uuid,
            ..
        } => RawDomain::Mac {
            fs_type: "apfs".to_string(),
            local: true,
            dev,
            ino,
            volume_uuid,
        },
        RawDomain::Windows {
            volume_guid,
            serial,
            id,
            ..
        } => RawDomain::Windows {
            fs_name: "NTFS".to_string(),
            volume_guid,
            serial,
            id,
        },
        RawDomain::Other => RawDomain::Other,
    }
}
