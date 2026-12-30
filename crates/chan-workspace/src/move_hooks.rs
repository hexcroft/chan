//! Test seam of a move: named points, fed observations and a forced class.
//!
//! A move is made of steps a test must be able to see, fail and stand in
//! for, on a host whose volume may be none the move's rules name. Four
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
//!   [`feed_number`] is what a read of the file number at one path answers,
//!   and [`renumber`] moves the device of every read under a root, as a
//!   restart may.
//! - [`force_class`] answers in the classifier's place for one root, and
//!   while it forces the stable arm every read under that root of a
//!   filesystem the rules do not name answers one they do, every other
//!   field the volume's own. [`volume`] is how a test of a move picks
//!   between that and a real volume.
//! - [`feed_case_only`] has a plan take one move as a change of its entry's
//!   stored case, on a volume that folds nothing, and [`feed_name`] gives
//!   a plan the first private name it draws.
//!
//! Each tool is held by a guard and ends when the guard drops. Compiled for
//! this crate's tests and for downstream builds that enable `test-hooks`; a
//! build without the feature has none of it, and names none of it.

use std::cell::RefCell;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use crate::file_identity::FileNumber;
use crate::move_volume::{classify_walks, label, read_domain, same_domain, Classified};
use crate::sidecar_store::stages::{self, Stage};
use crate::{MoveArm, MoveLeg, RawDomain};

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
    /// A read of an entry's file number, by its name or from a handle of
    /// it, its scope the workspace root and its item the entry's
    /// root-relative path, the empty string for the root.
    NumberRead,
    /// The check that the path a workspace root is registered at still
    /// holds the directory that was opened, reached before the path's
    /// number is read. Its item is the empty string.
    ObserveRootCheck,
    /// An observation's open of a folder on the way to its file, to list
    /// it. Its item is the folder's root-relative path.
    ObserveOpenDir,
    /// An observation's listing of a folder for one name's exact spelling.
    /// Its item is the root-relative path of the name looked for.
    ObserveList,
    /// The open of a file a look is about to read. Its item is the file's
    /// path as the look was given it.
    ObserveOpen,
    /// The read of a file a look opened. Its item is the file's path as the
    /// look was given it.
    ObserveRead,
    /// An observation's second walk from the root to its file, reached
    /// after the file was read. Its item is the file's root-relative path.
    ObserveRewalk,
    /// A numbered publication's open of its temporary by name, for the pin
    /// it holds through the rename, reached before the temporary's writable
    /// handle closes. Its item is the root-relative path of the file being
    /// published.
    PinOpen,
    /// The read of the file number of the handle a pin just opened. Its
    /// item is the root-relative path of the file being published.
    PinNumber,
    /// A numbered publication's look at the name it published, to compare
    /// the name's file number with its pin's, reached after the rename and
    /// every sync of the publication, the pin still held. Its item is the
    /// root-relative path of the file published.
    NumberedCompare,
    /// The orphan sweep's try for the writer lock of one metadata key, its
    /// scope the key's own directory and its item the empty string.
    SweepBeforeLock,
    /// The orphan sweep's look at one name of a metadata key that holds
    /// unsaved state, its scope the key's own directory and its item the
    /// name.
    SweepLook,
    /// One try of the orphan sweep at removing a child directory of a
    /// metadata key, its scope the key's own directory and its item the
    /// child's name.
    SweepChildRemove,
    /// A step of a move's records that is durable, reached once the store
    /// answered it done, whether it made the step or found it made and
    /// proved it, and before anything that depends on it. Its scope is the
    /// store's root and its item the store-relative path of the record
    /// written or removed. An error answered here makes the step's caller
    /// answer that it does not know the step done.
    Durable(Transition),
    /// A judged publication's read of the marks of the file at its name
    /// (its length, its modification time and its change time), for the
    /// last comparison of a judgment that compares whole numbers: reached
    /// once the one handle that comparison opened at the name answered the
    /// judged file's number, and before the marks are read from that same
    /// handle. Its item is the root-relative path of the file being
    /// published, under the scope of a numbered publication.
    JudgedStamp,
    /// The open of an entry for its metadata alone, by the name a look just
    /// saw the entry at: reached between that look and the open, on the
    /// platforms that make the two with two calls. Its scope and its item
    /// are those of the scope open on the thread that reaches it: the
    /// root-relative path of the file a numbered publication publishes, or
    /// of the entry a number is read of.
    EntryOpen,
    /// The class a plan of a move was given, reached as the plan begins and
    /// before it looks at anything. Its item is the move's source path.
    Classified(MoveArm),
    /// A plan's sync of one directory on the way from the folder that holds
    /// the destination's name up to the workspace root, that folder first
    /// and the root last. Its item is the directory's root-relative path,
    /// the empty string for the root.
    ParentChainSync,
    /// The end of a plan's syncs, reached once the directories synced were
    /// found still on the way to the root, and before the source is
    /// observed. Its item is the move's source path.
    Planned,
    /// The observation of one file a move represents, before the move is
    /// sealed. Its item is the file's root-relative path.
    SourceLook,
    /// A seal's check that what its plan and its evidence saw still stands:
    /// reached before the two parents are opened and the source's name is
    /// looked at. Its item is the move's source path.
    SealCheck,
    /// The exclusive create of a seal's placeholder at its reserved private
    /// name. Its item is that name's root-relative path.
    PlaceholderCreate,
    /// The sync of a placeholder's own file, through the handle that made
    /// it. Its item is the placeholder's root-relative path.
    PlaceholderFileSync,
    /// The sync of the folder a placeholder was made in. Its item is that
    /// folder's root-relative path, the empty string for the root.
    PlaceholderDirSync,
    /// A seal's look at its placeholder's name, which must hold the file
    /// its handle made. Its item is the placeholder's root-relative path.
    PlaceholderCheck,
    /// The sync of a directory on the way to a visible name of a move: in
    /// an unwind, the folder that holds the source's name, before the
    /// probe name, a second name of the same entry, is removed; in a
    /// replay, the folder that holds a source's name and then each
    /// directory above it up to the root, with nothing removed, before the
    /// source is observed again. Its item is that directory's root-relative
    /// path, the empty string for the root.
    VisibleSync,
    /// The unlink of a move's probe name. Its item is that name's
    /// root-relative path.
    ProbeRemove,
    /// The unlink of a placeholder. Its item is the placeholder's
    /// root-relative path.
    PlaceholderRemove,
    /// The sync of the folder a probe name is in, after the name was
    /// unlinked or found to hold nothing. Its item is that folder's
    /// root-relative path, the empty string for the root.
    ProbeRemoveSync,
    /// The sync of the folder a placeholder is in, after the placeholder
    /// was unlinked or its name found to hold nothing. Its item is that
    /// folder's root-relative path, the empty string for the root.
    PlaceholderRemoveSync,
    /// The leg a publication of a move takes, reached where the
    /// publication commits to it: for a regular file on Unix once the
    /// rename that refuses an existing name has moved the entry, or before
    /// the probe link where the filesystem has no such rename; for a
    /// folder, and for a file elsewhere, before the rename; for a change of
    /// a name's stored case once the first rename has returned, unless it
    /// answered that the filesystem has no such rename for a regular file
    /// on Unix. Its item is the move's source path.
    LegTaken(MoveLeg),
    /// The rename of a move's entry from its source to its destination, by
    /// the call that refuses an existing name. Its item is the move's
    /// source path.
    NativeRename,
    /// The sync of the source's folder after the rename took the entry out
    /// of it. Its item is that folder's root-relative path, the empty
    /// string for the root.
    NativeSourceSync,
    /// The sync of the destination's folder after the rename gave the
    /// entry its name there, reached before the destination is observed.
    /// Its item is that folder's root-relative path, the empty string for
    /// the root.
    NativeDestSync,
    /// The end of a publication, reached once every step of its leg was
    /// made and synced and before the move is answered as published. Its
    /// item is the move's source path.
    Published,
    /// The link of a move's source to its probe name. Its item is the
    /// probe name's root-relative path.
    ProbeLink,
    /// The sync of the folder a probe name is in, after the probe was
    /// linked, reached before the probe name is looked at. Its item is that
    /// folder's root-relative path, the empty string for the root.
    ProbeLinkSync,
    /// The rename of a move's source onto the placeholder at its private
    /// name, reached once the private name and the source were looked at
    /// again. Its item is the move's source path.
    Detach,
    /// The sync of the source's folder after the source was renamed onto
    /// its private name, reached before the private name is looked at. Its
    /// item is that folder's root-relative path, the empty string for the
    /// root.
    DetachSync,
    /// The link of the entry under a move's private name to its
    /// destination, by a call that refuses an existing name. Its item is
    /// the move's destination path.
    LinkDest,
    /// The sync of the destination's folder after the entry was linked
    /// there, reached before the destination is observed. Its item is that
    /// folder's root-relative path, the empty string for the root.
    LinkDestSync,
    /// The unlink of a move's private name, once its entry has another
    /// name. Its item is the private name's root-relative path.
    PrivateRemove,
    /// The sync of the folder a private name is in: in a link's leg and in
    /// its undoing, after the name was unlinked or found to hold nothing;
    /// in a replay of a move that only reserved its private names, once
    /// for each folder that holds one of them, whatever the names hold, an
    /// entry included, with nothing removed, before each name is looked at
    /// again. Its item is that folder's root-relative path, the empty
    /// string for the root.
    PrivateRemoveSync,
    /// The first rename of a change of a name's stored case: the entry
    /// from its source spelling to its private name. Its item is the
    /// move's source path.
    CaseFirstLeg,
    /// The sync of the folder after the first rename of a change of case,
    /// reached before the private name is looked at. Its item is that
    /// folder's root-relative path, the empty string for the root.
    CaseFirstSync,
    /// The second rename of a change of a name's stored case: the entry
    /// from its private name to its destination spelling. Its item is the
    /// move's destination path.
    CaseSecondLeg,
    /// The sync of the folder after the second rename of a change of case,
    /// reached before the two spellings are observed. Its item is that
    /// folder's root-relative path, the empty string for the root.
    CaseSecondSync,
    /// The unlink of the spare's placeholder, which a change of case that
    /// went by two renames never used. Its item is the spare's
    /// root-relative path.
    SpareRemove,
    /// The sync of the folder the spare is in, after its placeholder was
    /// unlinked or its name found to hold nothing. Its item is that
    /// folder's root-relative path, the empty string for the root.
    SpareRemoveSync,
    /// The call that gives the entry under a move's private name its
    /// source name again: a rename or a link that refuses an existing
    /// name. Its item is the move's source path.
    RestoreSource,
    /// The sync of the source's folder after an entry was given its source
    /// name again, reached before that name is looked at. Its item is that
    /// folder's root-relative path, the empty string for the root.
    RestoreSourceSync,
    /// An exclusive link or rename to the recorded path beside the source.
    BesidePublish,
    /// The sync of the source folder after publishing beside the source.
    BesidePublishSync,
    /// The end of the move of the root of a move's histories in its store,
    /// reached once that root is proved at its destination's name or at
    /// none, and with nothing of the store looked at for a move that
    /// declares no history
    /// ([`PublishedMove::install_root`](crate::PublishedMove::install_root)).
    /// Its item is the move's source path.
    RootInstalled,
    /// Reversal of the history root, under the store's scope at the source path.
    ReverseRoot,
    /// The end of one store part's install from a published move's cursor
    /// ([`VerifiedParts::install`](crate::VerifiedParts::install)),
    /// reached once an entry renamed where it stands, a journal, a
    /// document's record or a drawing's record is installed, and for no
    /// other part. It is under the store's root, and its item is the
    /// store-relative name the part has after the move.
    PartInstalled,
    /// Before each source file of a move is looked at by
    /// [`PublishedMove::remove_sources`](crate::PublishedMove::remove_sources),
    /// ahead of every look at it, whatever the call then does with it:
    /// removes it, proves its absence, or leaves it as the very file its
    /// new name holds. It is under the store's root, and its item is the
    /// file's store-relative name before the move.
    PairRemove,
    /// The end of the removal of a move's source files, reached by the
    /// call that finds none left. Its item is the move's source path.
    SourcesRemoved,
    /// The end of a move, reached once its done record is at its name
    /// ([`PublishedMove::commit`](crate::PublishedMove::commit)). Its item
    /// is the move's source path.
    Finished,
    /// A replay of a workspace's moves, once it read every record of the
    /// store and before it takes any move for itself
    /// ([`Workspace::replay_moves`](crate::Workspace::replay_moves)). Its
    /// item is the empty string.
    ReplayScanned,
    /// A look at one private name a move's record names, before the
    /// folder that holds it is walked to. Its item is the private name's
    /// root-relative path.
    PrivateLook,
    /// A replay's observation of the name a move takes its entry from.
    /// Its item is the move's source path.
    ReplaySourceLook,
    /// The end of a replay's work on one move it took for itself, reached
    /// before it lets the move go. Its item is the move's source path.
    IntentReplayed,
}

/// A step of a move's records in its store, as [`Point::Durable`] names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transition {
    /// A held envelope that holds paths is at its name, beside its open
    /// record.
    Held,
    /// A held envelope that holds no path, and so records private names
    /// alone, is at its name, beside its open record.
    DebtRecorded,
    /// An open record is gone from its name.
    OpenRemoved,
    /// A held envelope is gone from its name.
    HeldRemoved,
    /// A done record past its keeping time is gone from its name.
    DonePruned,
    /// A held envelope in which one more path is retiring is at its name,
    /// in the place of the one that held that path pending.
    HeldAdvanced,
    /// A held envelope in which one more path is released is at its name,
    /// in the place of the one that held that path retiring.
    PathReleased,
    /// A held envelope that owes one private name less is at its name, in
    /// the place of the one that owed it.
    DebtCleared,
    /// A move's open record is at its name, with its place in the store's
    /// sequence and no witness of a placeholder.
    Sealed,
    /// A move's open record that holds the witness of its placeholder is at
    /// its name, in the place of the one that held none.
    Witnessed,
    /// The open record names the visible path for a displaced entry.
    BesideRecorded,
    /// A move's open record whose private name is the spare, with the
    /// spare's witness as its placeholder's, is at its name, in the place
    /// of the one that sealed the spare beside the private name.
    SpareSwitched,
    /// A move's open record with every history landed, its installed
    /// switch set, is at its name, in the place of the one before it.
    Installed,
    /// A move's done record is at its name, in the place of its installed
    /// open record.
    Completed,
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
    /// What a read of the file number of `rel` answers under `root`.
    Number {
        root: PathBuf,
        rel: String,
        number: FileNumber,
    },
    /// What is added to the device of every read under `root`.
    Renumber { root: PathBuf, delta: u64 },
    /// Whether the move whose source is `item` under `root` changes the
    /// stored case of its entry's name.
    CaseOnly { root: PathBuf, item: String },
    /// The first private name the next plan under `root` draws.
    Name { root: PathBuf, name: String },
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

/// Answer `number` for every read of the file number of `rel` under the
/// workspace root `root`, the empty `rel` being the root itself, until the
/// guard drops: a look at the name and a read of a handle of the entry
/// alike, so two reads of the one entry made while the feed lives agree.
/// The feed acts from the moment it is armed: a number a workspace kept
/// before that, its root's at its open among them, stays what was read. The
/// read's point is reached first, so an observer can still fail it, and the
/// read is still made, so its own failure is still the answer. A fed number
/// is answered as fed, whatever [`renumber`] adds under that root.
pub fn feed_number(root: &Path, rel: &str, number: FileNumber) -> Fed {
    feed(Feed::Number {
        root: root.to_path_buf(),
        rel: rel.to_string(),
        number,
    })
}

/// Add `delta` to the device of every file number and of every volume read
/// under the workspace root `root`, the root's own included, until the guard
/// drops: what a restart does to the device numbers of a volume. Only a
/// device of the Unix shape moves; an inode, a mount id, a filesystem id, a
/// volume serial number and a 128-bit file id stay. A read fed for its own
/// path ([`feed_number`], [`feed_domain`]) is answered as fed. Armed before
/// a workspace is opened on `root`, the number that workspace keeps of its
/// root carries `delta` as every later read does; armed after, it does not.
pub fn renumber(root: &Path, delta: u64) -> Fed {
    feed(Feed::Renumber {
        root: root.to_path_buf(),
        delta,
    })
}

/// Answer that the move whose source is `item`, a root-relative path under
/// the workspace root `root`, changes only the stored case of its entry's
/// name, until the guard drops: a plan of that move whose two paths lie in
/// one folder takes the two renames of a case change, whatever the volume
/// folds and whatever its destination's name holds. A move whose two paths
/// are the same path, or lie in two folders, is judged as it is.
pub fn feed_case_only(root: &Path, item: &str) -> Fed {
    feed(Feed::CaseOnly {
        root: root.to_path_buf(),
        item: item.to_string(),
    })
}

/// Make `name` the first private name the next plan under the workspace
/// root `root` draws, in the place of the first name it would take from the
/// atomic writer's counter. The name is drawn once, by the first private
/// name a plan reserves after the feed is armed, and is judged as a drawn
/// one is: a name the store's records already hold is passed over. The
/// feed ends when it is drawn or when the guard drops.
pub fn feed_name(root: &Path, name: &str) -> Fed {
    feed(Feed::Name {
        root: root.to_path_buf(),
        name: name.to_string(),
    })
}

/// The file number of the entry with the 128-bit file id `id` on the volume
/// with the serial number `serial`, as Windows numbers an entry.
pub fn number_of_id_info(serial: u64, id: [u8; 16]) -> FileNumber {
    FileNumber::from_id_info(serial, id)
}

/// The file number of the entry with the inode `ino` on the device `dev`,
/// as Unix numbers an entry.
pub fn number_unix(dev: u64, ino: u64) -> FileNumber {
    FileNumber::unix(dev, ino)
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

/// Reach `point` for the scope open on this thread ([`scoped`]): its root
/// is the reach's scope and its path the item, and the reach is
/// [`reach_at`]'s. Code that holds neither a root nor a path names its
/// points so, under the scope the rooted layer above it opened. With no
/// scope open the point reaches nobody and answers success.
pub(crate) fn reach(point: Point) -> io::Result<()> {
    let open = SCOPES.with(|scopes| scopes.borrow().last().cloned());
    match open {
        Some((root, item)) => reach_at(&root, &item, point),
        None => Ok(()),
    }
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

/// Whether a feed says that the move whose source is `item` under `root`
/// changes only the stored case of its entry's name ([`feed_case_only`]).
pub(crate) fn fed_case_only(root: &Path, item: &str) -> bool {
    lock(&FEEDS).iter().any(|(_, feed)| {
        matches!(feed, Feed::CaseOnly { root: fed, item: of } if fed == root && of == item)
    })
}

/// The first private name fed for the root of the scope open on this
/// thread ([`feed_name`]), the newest feed deciding, taken out of the feeds
/// so that it is drawn once. `None` with no scope open or no name fed.
pub(crate) fn fed_name() -> Option<String> {
    let root = SCOPES.with(|scopes| scopes.borrow().last().map(|(root, _)| root.clone()))?;
    let mut feeds = lock(&FEEDS);
    let newest = feeds
        .iter()
        .rposition(|(_, feed)| matches!(feed, Feed::Name { root: fed, .. } if *fed == root))?;
    match feeds.remove(newest).1 {
        Feed::Name { name, .. } => Some(name),
        _ => None,
    }
}

/// `read`, a read made under `root`, as a forced stable class has it
/// answered ([`force_class`]): a filesystem with no name in a move record
/// becomes one with a name, and nothing else changes. With no such class
/// forced under `root` it is `read`.
///
/// Either way the read's device carries what a renumbering of `root` adds
/// to it ([`renumber`]).
pub(crate) fn relabelled(root: &Path, read: RawDomain) -> RawDomain {
    let mut read = read;
    if let RawDomain::Linux { dev, .. } | RawDomain::Mac { dev, .. } = &mut read {
        *dev = dev.wrapping_add(renumbering(&lock(&FEEDS), root));
    }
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

/// What is added to every device read under `root`, the newest
/// [`renumber`] deciding; zero with none.
fn renumbering(feeds: &[(u64, Feed)], root: &Path) -> u64 {
    let newest = feeds.iter().rev().find_map(|(_, feed)| match feed {
        Feed::Renumber { root: fed, delta } if fed == root => Some(*delta),
        _ => None,
    });
    newest.unwrap_or(0)
}

thread_local! {
    /// The root and the root-relative path the number reads of this thread
    /// are of, the scope opened last at the end.
    static SCOPES: RefCell<Vec<(PathBuf, String)>> = const { RefCell::new(Vec::new()) };
}

/// Closes the scope it opened when dropped, on the thread that opened it:
/// the scope that was open before it is the thread's again. A guard that
/// outlives one opened before it closes that one's scope with its own.
#[must_use = "the scope closes when the guard drops"]
pub(crate) struct Scoped {
    /// How many scopes were open on the thread when this one was opened.
    depth: usize,
    _thread: PhantomData<*const ()>,
}

impl Drop for Scoped {
    fn drop(&mut self) {
        SCOPES.with(|scopes| scopes.borrow_mut().truncate(self.depth));
    }
}

/// Say that the number reads this thread makes until the guard drops are of
/// the entry at `item` under `root`: that is the key [`seen_number`]
/// answers them by. A scope opened while another is open replaces it until
/// its own guard drops.
pub(crate) fn scoped(root: &Path, item: &str) -> Scoped {
    let depth = SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        scopes.push((root.to_path_buf(), item.to_string()));
        scopes.len() - 1
    });
    Scoped {
        depth,
        _thread: PhantomData,
    }
}

/// `read`, a file number a reader just read, as the thread's open scope has
/// it answered: the number fed for that root and path ([`feed_number`]),
/// the newest feed deciding, and otherwise `read` with the root's
/// renumbering added to its device ([`renumber`]). With no scope open it is
/// `read`.
pub(crate) fn seen_number(read: FileNumber) -> FileNumber {
    SCOPES.with(|scopes| {
        let scopes = scopes.borrow();
        let Some((root, rel)) = scopes.last() else {
            return read;
        };
        let feeds = lock(&FEEDS);
        let fed = feeds.iter().rev().find_map(|(_, feed)| match feed {
            Feed::Number {
                root: fed,
                rel: of,
                number,
            } if fed == root && of == rel => Some(*number),
            _ => None,
        });
        fed.unwrap_or_else(|| read.shifted(renumbering(&feeds, root)))
    })
}
