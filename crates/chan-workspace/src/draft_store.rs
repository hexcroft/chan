//! Draft lifecycle store outside a workspace's user tree.
//!
//! A standalone terminal window edits the machine's own filesystem through
//! [`crate::MiniWorkspace`], which deliberately carries no workspace
//! machinery. A registered workspace also keeps new drafts outside its
//! user root, under its metadata-key sidecar. `DraftStore` wraps the same
//! path-parameterized [`drafts`] and [`trash`] primitives for both: the
//! standalone embedder injects its state root (the desktop's `~/.chan`,
//! or a devserver's `~/.chan/devserver`), while `Workspace` injects its
//! `<chan home>/workspaces/<metadata_key>` root.
//!
//! Layout under the injected root:
//!
//! ```text
//! <root>/Drafts/<name>/...                     one directory per draft
//! <root>/drafts-trash/<id>/{payload,meta.json} discarded drafts, flat
//! <root>/drafts-staging/<name>.<stamp>/...     drafts being built or retired
//! <root>/drafts-staging/<name>.kept[-<n>]/... changed drafts no move put back
//! ```
//!
//! Registered workspace drafts also carry a private `.chan-draft-id` file
//! containing `v1:` plus 64 lowercase SHA-256 hex digits and a newline.
//! Its input combines timestamp, PID, a process counter and process entropy.
//! This is a non-secret stale-writer identity, not an authorization token;
//! the draft file facade hides it and promotion excludes it. Standalone
//! drafts do not create or hide the marker.
//!
//! `Drafts` is capitalized because draft text is user content; the
//! standalone File Browser can browse it directly, while a workspace
//! window uses a distinct draft file root. `drafts-trash` and
//! `drafts-staging` are lowercase machine state.
//!
//! A store's creates, where the filesystem has the no-replace rename, never
//! leave a half-made draft in `Drafts/`, and a workspace store's promotions
//! never leave a half-removed one. A new draft is built under
//! `drafts-staging/` (a workspace store's marker, then its seeded primary)
//! and published by one rename that refuses an existing name, and a
//! workspace promotion retires its source into `drafts-staging/` by one
//! rename before removing it, so the list and the preflight, which read
//! `Drafts/` without a lock, see a draft complete or not at all. Name
//! allocation reads `Drafts/` the same way and counts the name of every
//! entry there, a draft or not. Nothing is ever staged inside `Drafts/`.
//! The two directories are siblings under the canonical store root, so the
//! rename is atomic within one filesystem (`RENAME_NOREPLACE` on Linux,
//! `RENAME_EXCL` on macOS) or one volume (`MoveFileExW` on Windows), unless
//! one of the names is a mount point; then the rename answers `EXDEV` or
//! `ERROR_NOT_SAME_DEVICE` and the create fails and removes its entry,
//! copying nothing. A filesystem without the no-replace flag publishes the
//! draft as `no_replace` publishes a directory there: an exclusive `mkdir`
//! of `Drafts/<name>`, then each staged directory by an exclusive `mkdir`
//! and each staged file by a link or an exclusive create inside it. A name
//! another writer took first, even by an empty directory, is refused and
//! kept, but a reader can list the new draft before its last file, and,
//! where the filesystem has no hard links either, read a file of it before
//! its last byte; a crash part way, or a failed install that keeps what
//! another writer put or changed inside, leaves part of a draft there. On
//! Windows a scanner holding a just-written file open refuses the move, and
//! the create fails the same way, as a discard's move into `drafts-trash`
//! can.
//! The trash root is dedicated and flat: entries sit directly under it in
//! the exact shape `trash::{list,sweep_expired,restore,purge_one}` handle,
//! and nothing else is ever placed inside (see the layout note in
//! `trash.rs` for why nesting inside a swept root destroys data).
//!
//! Draft content under `Drafts/` is served over the standalone capability
//! root in Files or a separate draft root in a workspace. This store owns
//! lifecycle only: create, list, inspect, discard into its trash, and
//! promote to a facade-resolved destination. A standalone store promotes
//! to a [`drafts::PromotionTarget`] its facade made
//! (`MiniWorkspace::resolve_write_target`), with the target's parent opened
//! through the facade's capability. A registered workspace promotes through
//! its own calls (`Workspace::plan_promotion` and the calls after it), for
//! which this store scans the draft and retires it. Either way this store
//! never resolves target paths.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::drafts::{self, DraftInspection, DraftIssue, DraftPromoteReport, DraftRef};
use crate::error::{ChanError, Result};
use crate::file_identity::{self, FileId, NodeId};
use crate::fs_ops;
use crate::trash::{self, TrashEmptyReport, TrashEntry, TRASH_RETENTION_SECS};

/// User-visible drafts directory name under the injected store root.
const DRAFTS_DIR_NAME: &str = "Drafts";

/// Dedicated flat trash root for discarded drafts, sibling of `Drafts`.
const TRASH_DIR_NAME: &str = "drafts-trash";

/// Where a draft is built before it is published into `Drafts/`, and where
/// a workspace store's promoted draft's source is retired before it is
/// removed, or kept when it changed and no move could put it back.
const STAGING_DIR_NAME: &str = "drafts-staging";

/// Age past which a staging entry is swept when a store opens. An entry
/// that old belongs to a create or a promotion that died with its process.
/// A workspace store opens only inside `Workspace::open`, which holds the
/// workspace's writer lock, so no other process works in the store
/// meanwhile, and a reopen in this process waits for the earlier handle's
/// operations to drain: that, not the age, is why its sweep cannot meet a
/// live operation. A standalone store has no such lock, so there the age is
/// the guard: a create stages and publishes within one call, far inside the
/// hour.
const STAGING_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// Trash origin-label prefix for a discarded library draft. `Drafts`, not
/// `.Drafts`: the label doubles as the restore destination relative to the
/// store root, and the store's directory is not dot-hidden.
const TRASH_LABEL: &str = "Drafts";

/// How many new names a changed draft that lost its name tries
/// ([`DraftStore::retire_promoted`]), and one no move placed tries in
/// staging ([`DraftStore::keep_in_staging`]). Each is the first free one a
/// look found, so only a writer that takes that very name in between costs
/// one.
const KEPT_NAME_PICKS: usize = 3;

/// The file of a recovered original's draft that holds the original's bytes.
const ORIGINAL_LEAF: &str = "original.bin";

/// The file of a recovered original's draft that says what it holds: the
/// draft's primary file.
const ORIGINAL_NOTE_LEAF: &str = "draft.md";

/// What a recovered original's stage is named by in `drafts-staging/`,
/// ahead of its stamp.
const ORIGINAL_STAGE_NAME: &str = "recovered-original";

/// The kind a recovered original too large to keep is refused as.
const ORIGINAL_KIND: &str = "recovered original";

static NEXT_DRAFT_ID: AtomicU64 = AtomicU64::new(1);

/// What [`DraftStore::retire_promoted`] did with a promoted draft.
#[derive(Debug)]
pub(crate) enum Retirement {
    /// The draft was what the promotion read, and it is removed.
    Removed,
    /// The draft changed after the promotion read it, and it is kept as
    /// the draft of this name.
    Kept(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreMode {
    Standalone,
    Workspace,
}

/// One store per standalone library or registered workspace. Cheap to
/// share behind an `Arc`; its mutex serializes mutating operations because
/// the underlying primitives carry no locking of their own.
pub struct DraftStore {
    /// Canonical injected root; restore destinations resolve against it.
    root_canon: PathBuf,
    /// `<root>/Drafts`, canonical-rooted. Materializes lazily on the
    /// first create so an untouched host has no `Drafts/`.
    drafts_dir: PathBuf,
    /// `<root>/drafts-trash`, canonical-rooted. Materializes on the
    /// first discard.
    trash_dir: PathBuf,
    /// `<root>/drafts-staging`, canonical-rooted. Materializes on the first
    /// create, or a workspace store's first promotion.
    staging_dir: PathBuf,
    mode: StoreMode,
    write_serial: Mutex<()>,
    /// Names being created, which [`Self::next_untitled_name`] skips so two
    /// creators in this process never build the same name at once.
    reserved: Mutex<HashSet<String>>,
    /// Each draft [`Self::keep_recovered`] or [`Self::publish_original`]
    /// published, by name, with its lifetime ID and what it was published to
    /// hold, for the life of this store object: the only drafts it ever
    /// takes as holding a recovered text or original. Held for the whole of
    /// a keep, so two keeps take turns, and for a publication of an original
    /// but not its stage, and a reproof ([`Self::reprove`]) but not its read
    /// of an original, so a keep never waits behind a stream. Boxed so that
    /// a store stays small beside the error string a workspace keeps in its
    /// place when the store cannot open.
    kept: Box<Mutex<HashMap<String, Kept>>>,
}

/// A draft this store object published to keep a recovered payload, as it
/// remembers it under the draft's name.
struct Kept {
    /// The draft's lifetime ID.
    id: String,
    /// What the draft was published to hold.
    payload: KeptPayload,
}

/// What a remembered draft was published to hold.
enum KeptPayload {
    /// A text, which a later keep compares with the draft's primary.
    Text,
    /// A recovered original, and the directory and files its stage made,
    /// each of which the draft must still hold, unwritten.
    Original {
        original: OriginalPayload,
        made: Box<StagedFiles>,
    },
}

/// What a recovered original's draft holds, as a later publication compares
/// it: the note its `draft.md` carries, and the length and SHA-256 of the
/// bytes of its `original.bin`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OriginalPayload {
    note: String,
    len: u64,
    sha256: [u8; 32],
}

impl OriginalPayload {
    /// The text of the draft's `draft.md`, from the payload alone, so equal
    /// payloads give equal text: the note, and the name, length and SHA-256
    /// of `original.bin`.
    fn note_text(&self) -> String {
        use std::fmt::Write as _;
        let hex = self
            .sha256
            .iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
        format!(
            "# Recovered original\n\n{}\n\n- File: `{ORIGINAL_LEAF}`\n- Size: {} bytes\n- SHA-256: `{hex}`\n",
            self.note, self.len
        )
    }
}

/// The directory and files a recovered original's stage made, each as a
/// look read it once the stage's handles were closed: a publication moves
/// the directory and leaves every mark of each file as it was.
#[derive(Clone, Copy, Debug)]
struct StagedFiles {
    dir: NodeId,
    marker: FileId,
    note: FileId,
    original: FileId,
}

/// A recovered original staged in its store's `drafts-staging/` by
/// [`crate::Workspace::stage_recovered_original`]: a private directory
/// holding the draft's lifetime marker, `original.bin` with the side's bytes
/// and `draft.md` naming them, each synced, read back and closed, the
/// directory synced and sealed. Published by
/// [`crate::Workspace::publish_recovered_original`]; dropping a stage that
/// was not published removes its directory, so a caller on an async runtime
/// drops it where it may block.
#[derive(Debug)]
pub struct StagedOriginal {
    /// The stage's directory, until a publication moves it or removes it.
    dir: StageDir,
    /// The staging directory of the store that made the stage.
    staging_dir: PathBuf,
    /// The lifetime ID the stage's marker carries.
    id: String,
    original: OriginalPayload,
    made: StagedFiles,
    /// What the seal read of the stage once it was complete.
    sealed: crate::no_replace::Manifest,
}

impl StagedOriginal {
    /// The lifetime ID the stage's marker carries, the draft's once it is
    /// published under it.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The number of bytes the stream took from the side, which
    /// `original.bin` holds.
    pub fn size(&self) -> u64 {
        self.original.len
    }

    /// The SHA-256 of the bytes `original.bin` holds.
    pub fn sha256(&self) -> [u8; 32] {
        self.original.sha256
    }
}

/// The directory of a stage this store made, removed when dropped unless a
/// publication took it away.
#[derive(Debug)]
struct StageDir(Option<PathBuf>);

impl StageDir {
    /// The directory's name in the staging directory, while it is there.
    fn leaf(&self) -> Option<&OsStr> {
        self.0.as_deref().and_then(Path::file_name)
    }

    /// Remove the directory, if it is still this stage's.
    fn remove(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Forget the directory, which a publication moved away.
    fn moved(&mut self) {
        self.0 = None;
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        self.remove();
    }
}

/// What a publication of an original does with its stage once the store's
/// locks are let go.
enum StageFate {
    /// The publication moved it into `Drafts/`.
    Moved,
    /// It is kept for the caller to publish under another name.
    Kept,
    /// It is removed.
    Removed,
}

/// The file a side's look opened, as a stage streams it.
struct Source<'a> {
    rel: &'a str,
    file: &'a cap_std::fs::File,
    /// The identity read from the handle when the look opened it.
    id: FileId,
    /// The length and SHA-256 of the bytes the look read, for a side read
    /// whole.
    read: Option<(u64, [u8; 32])>,
}

impl<'a> Source<'a> {
    /// The file `side`'s look opened, for a regular file within or past the
    /// look's bound; anything else is the error, naming why.
    fn of(side: &'a crate::DiskSide) -> Result<Self> {
        use crate::DiskSide;
        let not_kept = |why: String| {
            Err(ChanError::Io(format!(
                "no recovered original to keep: {why}"
            )))
        };
        match side {
            DiskSide::Within(read) => Ok(Self {
                rel: read.rel(),
                file: read.file(),
                id: read.id(),
                read: side.raw(),
            }),
            DiskSide::Past(past) => Ok(Self {
                rel: past.rel(),
                file: past.file(),
                id: past.id(),
                read: None,
            }),
            DiskSide::Absent(error) => not_kept(format!("nothing has the name ({error})")),
            DiskSide::NoLook(error) => not_kept(format!("no look was had ({error})")),
            DiskSide::Refused { error, .. } => {
                not_kept(format!("the look refused the entry ({error})"))
            }
            DiskSide::Inaccessible { error, .. } => {
                not_kept(format!("the look could not read the file ({error})"))
            }
        }
    }

    /// Whether the handle's identity, read from it now, is still the one
    /// the look read: the same node, length, modification time and change
    /// time, both change times readable.
    fn unchanged(&self) -> Result<bool> {
        let looked = |error: std::io::Error| {
            ChanError::io_with_context(error, format!("look at {} through its handle", self.rel))
        };
        let meta = self.file.metadata().map_err(looked)?;
        let now = file_identity::file_of_open(self.file, &meta).map_err(looked)?;
        Ok(now.is_some_and(|now| self.id.same_file_unchanged(&now)))
    }
}

/// A name held for one create, from its check to its publish or failure.
/// Dropping it releases the name, also when the create unwinds, so a name is
/// never left reserved for the life of the process.
struct Reservation<'a> {
    store: &'a DraftStore,
    name: String,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.store
            .reserved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.name);
    }
}

/// A create whose publication call returned success: the draft is in
/// `Drafts/` whatever its syncs answered.
struct Published {
    /// The lifetime ID a workspace store wrote.
    id: Option<String>,
    /// The first sync after the publication that failed, if one did.
    synced: Result<()>,
}

/// What [`crate::Workspace::keep_recovered_draft`] answers once the draft it
/// keeps holds the text,
/// [`crate::Workspace::publish_recovered_original`] once the draft holds the
/// original, and [`crate::Workspace::reprove_recovered_draft`] for either
/// proved again: a draft this workspace object published through the first
/// two, in this call or an earlier one.
#[derive(Debug)]
pub enum RecoveredDraft {
    /// Every sync of this call returned success, and a look at each name
    /// after the last of them found the draft's directory, its lifetime
    /// marker and its other files (a text's primary file; an original's
    /// `draft.md` and `original.bin`) to be the very ones synced, each file
    /// unwritten since it was read holding its bytes, or for an original
    /// since its stage wrote it: the text or the original is durable in the
    /// draft.
    Proven {
        /// The draft's lifetime ID.
        id: String,
    },
    /// The payload is not known to be durable in the draft: a sync of this
    /// call failed, or a name of the draft changed during the call, so what
    /// was synced may not be what the name holds.
    Unproven {
        /// The draft's lifetime ID.
        id: String,
        /// The sync that failed, or the name that changed.
        error: ChanError,
    },
}

impl RecoveredDraft {
    fn after(id: String, synced: Result<()>) -> Self {
        match synced {
            Ok(()) => Self::Proven { id },
            Err(error) => Self::Unproven { id, error },
        }
    }

    /// The draft's lifetime ID.
    pub fn id(&self) -> &str {
        match self {
            Self::Proven { id } | Self::Unproven { id, .. } => id,
        }
    }
}

/// What a recovered draft was kept or published to hold, as its caller
/// passes it back to [`crate::Workspace::reprove_recovered_draft`]: what
/// [`crate::Workspace::keep_recovered_draft`] was given for a text, or for an
/// original the note its stage was given
/// ([`crate::Workspace::stage_recovered_original`]) and the stage's
/// [`StagedOriginal::size`] and [`StagedOriginal::sha256`].
#[derive(Clone, Copy, Debug)]
pub enum RecoveredPayload<'a> {
    /// A kept text.
    Text {
        /// The name of the draft's primary file.
        primary_leaf: &'a str,
        /// The text its primary file holds.
        content: &'a str,
    },
    /// A published original.
    Original {
        /// The note the draft's `draft.md` carries.
        note: &'a str,
        /// The number of bytes the draft's `original.bin` holds.
        size: u64,
        /// The SHA-256 of those bytes.
        sha256: [u8; 32],
    },
    /// A published original, proved with no read of its `original.bin`: the
    /// draft must still hold the very files its stage made, each unwritten
    /// since, as a proof of [`Self::Original`] finds them once it has read
    /// the file.
    OriginalUnread {
        /// The note the draft's `draft.md` carries.
        note: &'a str,
        /// The number of bytes the draft's `original.bin` holds.
        size: u64,
        /// The SHA-256 of those bytes.
        sha256: [u8; 32],
    },
}

/// What a name this store remembers holds now ([`DraftStore::hold`],
/// [`DraftStore::hold_original`]).
enum Remembered {
    /// The draft published, holding what it was published to hold when it
    /// was read, with what proving it answered.
    Holds(Result<()>),
    /// Nothing has the name.
    Gone,
    /// Something else has it: another draft, the published one holding
    /// other text or written since, or an entry that cannot be read.
    Changed,
}

/// A file of a kept draft, holding the bytes the keep expects: the handle
/// they were read through, and what a look at the file's name saw before it
/// was opened, or for a recovered original's file, what a look saw once its
/// stage wrote it.
struct Held {
    file: std::fs::File,
    seen: FileId,
}

/// One sync that makes a published draft durable, named so that the drafts'
/// test seam has a step for each.
#[derive(Clone, Copy)]
enum Durable {
    /// A kept recovery's primary file.
    Primary,
    /// A kept recovery's lifetime marker.
    Marker,
    /// The draft's own directory.
    Draft,
    /// The drafts directory.
    Drafts,
    /// The staging directory.
    Staging,
    /// The store root.
    Root,
}

#[cfg(any(test, feature = "test-hooks"))]
impl Durable {
    fn step(self) -> crate::draft_hold::Step {
        match self {
            Self::Primary => crate::draft_hold::PRIMARY_SYNCING,
            Self::Marker => crate::draft_hold::MARKER_SYNCING,
            Self::Draft => crate::draft_hold::DRAFT_SYNCING,
            Self::Drafts => crate::draft_hold::DRAFTS_SYNCING,
            Self::Staging => crate::draft_hold::STAGING_SYNCING,
            Self::Root => crate::draft_hold::ROOT_SYNCING,
        }
    }
}

impl DraftStore {
    /// Open the store rooted at `store_root`, creating the root itself
    /// (but neither subdirectory) and canonicalizing it. Canonicalization
    /// is load-bearing: the serving layer maps `drafts_dir()` to a wire
    /// path by stripping the capability root's canonical form, and a
    /// symlinked component would make every served path unreadable
    /// through the symlink-inert facade. A symlink squatting on either
    /// subdirectory name is refused for the same reason.
    pub fn open(store_root: &Path) -> Result<Self> {
        Self::open_with_mode(store_root, StoreMode::Standalone)
    }

    /// Workspace drafts carry a private lifetime marker. Standalone Files
    /// uses `open` and keeps its existing visible file layout.
    pub(crate) fn open_workspace(store_root: &Path) -> Result<Self> {
        Self::open_with_mode(store_root, StoreMode::Workspace)
    }

    fn open_with_mode(store_root: &Path, mode: StoreMode) -> Result<Self> {
        std::fs::create_dir_all(store_root).map_err(|e| {
            ChanError::io_with_context(
                e,
                format!(
                    "failed to create drafts store root {}",
                    store_root.display()
                ),
            )
        })?;
        let root_canon = store_root.canonicalize().map_err(|e| {
            ChanError::io_with_context(
                e,
                format!("canonicalize drafts store root {}", store_root.display()),
            )
        })?;
        let drafts_dir = root_canon.join(DRAFTS_DIR_NAME);
        let trash_dir = root_canon.join(TRASH_DIR_NAME);
        let staging_dir = root_canon.join(STAGING_DIR_NAME);
        for dir in [&drafts_dir, &trash_dir, &staging_dir] {
            if let Ok(meta) = std::fs::symlink_metadata(dir) {
                if meta.file_type().is_symlink() {
                    return Err(ChanError::Io(format!(
                        "drafts store entry {} is a symlink; refusing an aliased store",
                        dir.display()
                    )));
                }
            }
        }
        let store = Self {
            root_canon,
            drafts_dir,
            trash_dir,
            staging_dir,
            mode,
            write_serial: Mutex::new(()),
            reserved: Mutex::new(HashSet::new()),
            kept: Box::new(Mutex::new(HashMap::new())),
        };
        store.sweep_expired();
        drafts::sweep_staging(&store.staging_dir, STAGING_MAX_AGE);
        Ok(store)
    }

    /// Absolute canonical-rooted drafts directory. May not exist until
    /// the first create.
    pub fn drafts_dir(&self) -> &Path {
        &self.drafts_dir
    }

    /// Pick the smallest unused `untitled-N` name, the same algorithm the
    /// workspace lane uses: `untitled`, then `untitled-1`, filling gaps. A
    /// name any entry of the drafts directory has counts as used, a draft or
    /// not, and so does a name being created in this process. Racy against
    /// a creator elsewhere by design; the create refuses the loser, who
    /// retries with a re-resolved name.
    pub fn next_untitled_name(&self) -> Result<String> {
        self.next_untitled_name_by(|name| self.name_held(name))
    }

    /// [`next_untitled_name`](Self::next_untitled_name) with `held` as the
    /// look that asks the filesystem for a name. The listing of the drafts
    /// directory answers first, but by exact spelling only, so a name it
    /// calls free is free only once `held`, the look the create itself
    /// takes, finds nothing under it: on a case-insensitive filesystem
    /// `untitled` is taken by an entry spelled `Untitled`.
    fn next_untitled_name_by(&self, held: impl Fn(&str) -> bool) -> Result<String> {
        self.first_free_name("untitled", held)
    }

    /// The first of `base`, `base-1`, `base-2` and so on that no entry of
    /// the drafts directory has and no create in this process holds, as
    /// [`next_untitled_name_by`](Self::next_untitled_name_by) looks.
    fn first_free_name(&self, base: &str, held: impl Fn(&str) -> bool) -> Result<String> {
        let occupied = drafts::occupied_names(&self.drafts_dir)?;
        let reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        let taken = |name: &str| {
            occupied.contains(std::ffi::OsStr::new(name)) || reserved.contains(name) || held(name)
        };
        if !taken(base) {
            return Ok(base.to_string());
        }
        let mut i: u32 = 1;
        loop {
            let candidate = format!("{base}-{i}");
            if !taken(&candidate) {
                return Ok(candidate);
            }
            i += 1;
        }
    }

    /// Create a draft whole and publish it as `Drafts/<name>`: its staging
    /// entry gets the lifetime marker (a workspace store's) and then the
    /// primary file `primary_leaf` seeded with `content`, and one publication
    /// that refuses an existing name moves it into `Drafts/` (a rename, or
    /// where the filesystem has none that refuses, an install child by
    /// child). Returns the lifetime ID a workspace store wrote; a standalone
    /// store writes none. A name any entry of `Drafts/` has, a draft or not,
    /// or that is being created in this process, is `PathAlreadyExists`, and
    /// so is one taken while the draft is built, whatever took it, which is
    /// kept as it is. A failure before the publication removes the entry and
    /// publishes nothing. After the publication the draft's own directory,
    /// `Drafts`, the staging directory and the store root are synced, in that
    /// order; a failure of any of them is the error, with the draft
    /// published.
    pub fn create_draft(
        &self,
        name: &str,
        primary_leaf: &str,
        content: &str,
    ) -> Result<Option<String>> {
        let published = self.create(name, primary_leaf, content, |root, _| {
            self.sync_new(root, name)
        })?;
        published.synced.map(|()| published.id)
    }

    /// [`create_draft`](Self::create_draft), answering once the publication
    /// call returned success whatever its syncs answered. `settle` makes the
    /// published draft durable ([`publish`](Self::publish)).
    fn create(
        &self,
        name: &str,
        primary_leaf: &str,
        content: &str,
        settle: impl FnOnce(&cap_std::fs::Dir, Option<&str>) -> Result<()>,
    ) -> Result<Published> {
        drafts::validate_name(name)?;
        drafts::validate_name(primary_leaf)?;
        if self.mode == StoreMode::Workspace
            && primary_leaf.eq_ignore_ascii_case(drafts::WORKSPACE_ID_FILE)
        {
            return Err(ChanError::ProtectedPath(primary_leaf.to_string()));
        }
        let _reserved = self.reserve(name)?;
        let stage_error =
            |error| ChanError::io_with_context(error, format!("failed to stage draft `{name}`"));
        let entry = drafts::staging_entry(&self.staging_dir, name).map_err(stage_error)?;
        std::fs::create_dir(&entry).map_err(stage_error)?;
        let created = self
            .stage(&entry, primary_leaf, content)
            .and_then(|id| self.publish(&entry, name, id, settle));
        if created.is_err() {
            // A published entry has left this path, so this removes only
            // one that never reached `Drafts/`.
            let _ = std::fs::remove_dir_all(&entry);
        }
        created
    }

    /// Keep `content`, the text of a document whose file is gone, as the
    /// workspace draft `name` with the primary file `primary_leaf`, and say
    /// whether this call proved it durable. The only drafts this ever takes
    /// as holding the text are the ones it published itself, which this
    /// store object remembers for its life by name and lifetime ID.
    ///
    /// - A remembered name whose draft still carries the remembered ID and
    ///   whose primary holds exactly `content` makes no second draft: it is
    ///   synced and proven again ([`hold`](Self::hold)).
    /// - A remembered name whose draft is gone is forgotten and created anew.
    ///   One whose draft carries another ID, holds other text or cannot be
    ///   read is forgotten and is `PathAlreadyExists`.
    /// - Any other name, a name remembered for a recovered original
    ///   ([`publish_original`](Self::publish_original)) among them, is
    ///   created as `create_draft` creates it, except that once its
    ///   publication returned success the draft is read back by its names,
    ///   synced and proven as a remembered one is, and it is remembered.
    ///
    /// The answer is [`RecoveredDraft::Proven`] only where every sync
    /// returned success and a look at each name after the last sync found
    /// the very directory and files that were synced, each file unwritten
    /// since it was read. A name that changed meanwhile, as a sync that
    /// failed, is [`RecoveredDraft::Unproven`], and a later keep under the
    /// name reads it again. A write to the draft after that last look is not
    /// ordered with this call: a write through the draft file facade takes
    /// no lock this call holds.
    ///
    /// An error publishes nothing. A name taken by anything this did not
    /// publish is `PathAlreadyExists`, also a draft holding this very text: a
    /// draft found on disk is never taken as proof, synced or written here.
    pub(crate) fn keep_recovered(
        &self,
        name: &str,
        primary_leaf: &str,
        content: &str,
    ) -> Result<RecoveredDraft> {
        if self.mode != StoreMode::Workspace {
            return Err(ChanError::Io(
                "standalone drafts have no workspace lifetime ID".into(),
            ));
        }
        drafts::validate_name(name)?;
        drafts::validate_name(primary_leaf)?;
        if primary_leaf.eq_ignore_ascii_case(drafts::WORKSPACE_ID_FILE) {
            return Err(ChanError::ProtectedPath(primary_leaf.to_string()));
        }
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let remembered = match kept.get(name) {
            Some(Kept {
                id,
                payload: KeptPayload::Text,
            }) => Some(id.clone()),
            _ => None,
        };
        if let Some(id) = remembered {
            match self.remembered(name, primary_leaf, &id, content)? {
                Remembered::Holds(synced) => return Ok(RecoveredDraft::after(id, synced)),
                Remembered::Gone => {
                    kept.remove(name);
                }
                Remembered::Changed => {
                    kept.remove(name);
                    return Err(ChanError::PathAlreadyExists(name.to_string()));
                }
            }
        }
        let published = self.create(name, primary_leaf, content, |root, id| {
            let Some(id) = id else {
                return Err(ChanError::Io(format!(
                    "draft `{name}` was published without a lifetime ID"
                )));
            };
            match self.hold(root, name, primary_leaf, id, content) {
                Remembered::Holds(proven) => proven,
                Remembered::Gone | Remembered::Changed => Err(changed_while_kept(
                    name,
                    "its name no longer holds the draft published",
                )),
            }
        })?;
        let id = published
            .id
            .expect("a workspace draft store writes a lifetime marker");
        kept.insert(
            name.to_string(),
            Kept {
                id: id.clone(),
                payload: KeptPayload::Text,
            },
        );
        Ok(RecoveredDraft::after(id, published.synced))
    }

    /// What the remembered name `name` holds now ([`hold`](Self::hold)),
    /// read under the serial lock so no discard, promotion or restore moves
    /// it meanwhile.
    fn remembered(
        &self,
        name: &str,
        primary_leaf: &str,
        id: &str,
        content: &str,
    ) -> Result<Remembered> {
        let _serial = self.serial();
        let root = self.open_root()?;
        Ok(self.hold(&root, name, primary_leaf, id, content))
    }

    /// What the draft `name` under the store root `root` holds, each name on
    /// its way looked at without following a link and opened as what that
    /// look saw. `Gone`: `Drafts` or the draft's name holds nothing.
    /// `Changed`: either holds anything but a directory, or the draft's
    /// marker does not carry the lifetime ID `id`, or its primary
    /// `primary_leaf` does not hold exactly `content`, or one cannot be read.
    ///
    /// Otherwise `Holds`, with what proving the draft answered: the primary
    /// is synced through the handle its text was read by, then the marker
    /// likewise, then the publication's directories
    /// ([`sync_published`](Self::sync_published)), and then each name is
    /// looked at again ([`still_named`]) and must hold the very directory
    /// and files that were synced, each file unwritten since it was read. The
    /// first failure, or the first name that changed, is the error.
    fn hold(
        &self,
        root: &cap_std::fs::Dir,
        name: &str,
        primary_leaf: &str,
        id: &str,
        content: &str,
    ) -> Remembered {
        let (drafts_node, drafts) = match remembered_dir(root, DRAFTS_DIR_NAME) {
            Ok(named) => named,
            Err(found) => return found,
        };
        let (draft_node, draft) = match remembered_dir(&drafts, name) {
            Ok(named) => named,
            Err(found) => return found,
        };
        let Some(marker) = file_holding(&draft, drafts::WORKSPACE_ID_FILE, format!("{id}\n"))
        else {
            return Remembered::Changed;
        };
        let Some(primary) = file_holding(&draft, primary_leaf, content) else {
            return Remembered::Changed;
        };
        let dir = self.drafts_dir.join(name);
        let proven = self
            .sync_at(Durable::Primary, &dir.join(primary_leaf), || {
                sync_file_handle(&primary.file)
            })
            .and_then(|()| {
                self.sync_at(
                    Durable::Marker,
                    &dir.join(drafts::WORKSPACE_ID_FILE),
                    || sync_file_handle(&marker.file),
                )
            })
            .and_then(|()| self.sync_published(root, &draft, name))
            .and_then(|()| {
                still_named(
                    root,
                    name,
                    (drafts_node, draft_node),
                    &draft,
                    &[
                        (drafts::WORKSPACE_ID_FILE, &marker),
                        (primary_leaf, &primary),
                    ],
                )
            });
        Remembered::Holds(proven)
    }

    /// Stage the file `side`'s look opened as a recovered original
    /// ([`StagedOriginal`]) that `note` describes, refusing more than `cap`
    /// bytes. No lock of this store is taken at any point, so no keep and no
    /// publication waits behind the stream.
    ///
    /// The side is a regular file within or past the look's bound; anything
    /// else is the error, naming why. A side past `cap` by the look's stat is
    /// `WriteTooLarge` with nothing staged. Otherwise a private directory is
    /// made in `drafts-staging/` and gets, in this order, the lifetime marker
    /// with an ID minted here, `original.bin` and `draft.md`.
    /// `original.bin` is streamed from the side's first byte through the
    /// look's own handle, by reads that name their offset, so the name is
    /// never opened again and whatever holds it now is never read; the
    /// stream reads at most one byte past the look's length, and past
    /// `cap`. Its length and SHA-256 are the draft's. `draft.md` names
    /// `original.bin`, the note, that length and that SHA-256, and nothing
    /// else, so equal sides with equal notes give equal text. Each file is
    /// synced and read back through the handle that wrote it, then closed,
    /// which a Windows move of the directory needs; then the directory is
    /// synced and sealed.
    ///
    /// A side that grew while it was streamed is `WriteTooLarge`, its limit
    /// the look's length. A side whose handle's identity, read before the
    /// stream and after it, is not the look's in node, length, modification
    /// and change time, whose stream gave other than the look's length, or,
    /// read whole by the look, other than the look's bytes, changed while it
    /// was copied: `WriteConflict`. Either way the stage is removed and the
    /// side is not written. A write in place that keeps the length and lands
    /// within one tick of the file system's clock moves neither time and is
    /// not seen.
    pub(crate) fn stage_original(
        &self,
        side: &crate::DiskSide,
        note: &str,
        cap: u64,
    ) -> Result<StagedOriginal> {
        if self.mode != StoreMode::Workspace {
            return Err(ChanError::Io(
                "standalone drafts have no workspace lifetime ID".into(),
            ));
        }
        let source = Source::of(side)?;
        let size = source.id.len();
        if size > cap {
            return Err(ChanError::WriteTooLarge {
                kind: ORIGINAL_KIND,
                size,
                limit: cap,
            });
        }
        let stage_error =
            |error| ChanError::io_with_context(error, "failed to stage a recovered original");
        let path =
            drafts::staging_entry(&self.staging_dir, ORIGINAL_STAGE_NAME).map_err(stage_error)?;
        std::fs::create_dir(&path).map_err(stage_error)?;
        let dir = StageDir(Some(path.clone()));
        let id = mint_draft_id();
        write_staged(
            &path,
            drafts::WORKSPACE_ID_FILE,
            format!("{id}\n").as_bytes(),
        )?;
        let mut file = create_staged(&path, ORIGINAL_LEAF)?;
        let (len, sha256) = self.stream_original(&source, &mut file, cap)?;
        settle_staged(file, &path.join(ORIGINAL_LEAF), len, sha256)?;
        let original = OriginalPayload {
            note: note.to_string(),
            len,
            sha256,
        };
        write_staged(&path, ORIGINAL_NOTE_LEAF, original.note_text().as_bytes())?;
        let (made, sealed) = seal_original(&self.staging_dir, &path)?;
        Ok(StagedOriginal {
            dir,
            staging_dir: self.staging_dir.clone(),
            id,
            original,
            made,
            sealed,
        })
    }

    /// Stream the file `source` names into `to` from its first byte, through
    /// its own handle by reads that name their offset, at most one byte past
    /// the look's length and past `cap`, and answer the length and SHA-256
    /// streamed; the refusals are [`stage_original`](Self::stage_original)'s.
    fn stream_original(
        &self,
        source: &Source<'_>,
        to: &mut std::fs::File,
        cap: u64,
    ) -> Result<(u64, [u8; 32])> {
        use std::io::Write as _;
        let copying = |error: std::io::Error| {
            ChanError::io_with_context(
                error,
                format!("failed to copy {} into its stage", source.rel),
            )
        };
        if !source.unchanged()? {
            return Err(changed_while_copied());
        }
        let looked = source.id.len();
        let bound = looked.min(cap);
        let limit = bound.saturating_add(1);
        let mut chunk = vec![0u8; crate::workspace::BINARY_STREAM_CHUNK_SIZE];
        let mut digest = Sha256::new();
        let mut read = 0u64;
        while read < limit {
            let want =
                usize::try_from(limit - read).map_or(chunk.len(), |room| room.min(chunk.len()));
            let got = match fs_ops::read_at(source.file, &mut chunk[..want], read) {
                Ok(0) => break,
                Ok(got) => got,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(copying(error)),
            };
            to.write_all(&chunk[..got]).map_err(copying)?;
            digest.update(&chunk[..got]);
            #[cfg(any(test, feature = "test-hooks"))]
            if read == 0 {
                recovered_original_hooks::run(
                    &self.drafts_dir,
                    source.rel,
                    recovered_original_hooks::Step::Streamed,
                );
            }
            read += got as u64;
        }
        if read > bound {
            let size = source
                .file
                .metadata()
                .map_or(read, |meta| meta.len().max(read));
            return Err(ChanError::WriteTooLarge {
                kind: ORIGINAL_KIND,
                size,
                limit: bound,
            });
        }
        let sha256: [u8; 32] = digest.finalize().into();
        if read != looked
            || !source.unchanged()?
            || source.read.is_some_and(|look| look != (read, sha256))
        {
            return Err(changed_while_copied());
        }
        Ok((read, sha256))
    }

    /// Publish `stage` as the draft `name` and say whether this call proved
    /// it durable, as [`keep_recovered`](Self::keep_recovered) proves a text.
    ///
    /// The stage, read again outside this store's locks, must be what its
    /// seal read; a stage published or removed, made by another store, or
    /// changed since is the error. Then this store's remembered drafts and
    /// its serial are held, for the reuse below, the publication, the syncs
    /// and the last look alone.
    ///
    /// - A name remembered for an original with the same note, length and
    ///   SHA-256 makes no second draft: where its directory and each of its
    ///   files are the very ones its stage made, unwritten since, it is
    ///   synced and proven again, its remembered ID is the answer and
    ///   `stage` is removed. A remembered draft that is gone is forgotten and
    ///   the publication goes ahead; one that changed is forgotten and is
    ///   `PathAlreadyExists`, `stage` kept.
    /// - Otherwise the stage is published whole by the native no-replace
    ///   rename of its directory, or nothing: a name taken by anything,
    ///   another draft, a remembered one holding another payload or one
    ///   that holds this very payload included, is `PathAlreadyExists` with
    ///   `stage` kept whole, so the caller can try the next name. Where the
    ///   filesystem has no native rename the answer is
    ///   `NoReplaceUnsupported`, nothing is made at the name and `stage` is
    ///   removed. Once published, the draft is proven as a reused one is,
    ///   and remembered.
    ///
    /// [`RecoveredDraft::Proven`] and [`RecoveredDraft::Unproven`] mean what
    /// they mean for a text: a sync that failed, or a name that changed after
    /// the publication, is `Unproven`, never a collision.
    pub(crate) fn publish_original(
        &self,
        stage: &mut StagedOriginal,
        name: &str,
    ) -> Result<RecoveredDraft> {
        if self.mode != StoreMode::Workspace {
            return Err(ChanError::Io(
                "standalone drafts have no workspace lifetime ID".into(),
            ));
        }
        drafts::validate_name(name)?;
        let Some(leaf) = stage.dir.leaf().map(OsStr::to_os_string) else {
            return Err(ChanError::Io(
                "this recovered original's stage was published or removed".into(),
            ));
        };
        if stage.staging_dir != self.staging_dir {
            return Err(ChanError::Io(
                "this recovered original was staged by another draft store".into(),
            ));
        }
        let root = self.open_root()?;
        let staging = root.open_dir(STAGING_DIR_NAME).map_err(|error| {
            ChanError::io_with_context(error, "failed to open the drafts staging directory")
        })?;
        let fresh = match crate::no_replace::seal(&staging, &leaf) {
            Ok(crate::no_replace::Seal::Dir(fresh)) if fresh == stage.sealed => fresh,
            Ok(_) => {
                stage.dir.remove();
                return Err(ChanError::Io(
                    "a recovered original's stage changed after it was sealed".into(),
                ));
            }
            Err(error) => {
                stage.dir.remove();
                return Err(ChanError::io_with_context(
                    error,
                    "failed to read a recovered original's stage",
                ));
            }
        };
        let (answer, fate) = self.place_original(&root, &staging, &leaf, fresh, stage, name);
        match fate {
            StageFate::Moved => stage.dir.moved(),
            StageFate::Kept => {}
            StageFate::Removed => stage.dir.remove(),
        }
        answer
    }

    /// The part of [`publish_original`](Self::publish_original) under this
    /// store's remembered drafts and serial: the reuse, the publication with
    /// `fresh`, what the stage read again outside them gave its seal, and the
    /// proof, with what is to become of the stage once the locks are let go.
    fn place_original(
        &self,
        root: &cap_std::fs::Dir,
        staging: &cap_std::fs::Dir,
        leaf: &OsStr,
        fresh: crate::no_replace::Manifest,
        stage: &StagedOriginal,
        name: &str,
    ) -> (Result<RecoveredDraft>, StageFate) {
        use crate::no_replace::{Seal, SealedPublication};
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let _serial = self.serial();
        let remembered = match kept.get(name) {
            Some(Kept {
                id,
                payload: KeptPayload::Original { original, made },
            }) if *original == stage.original => Some((id.clone(), **made)),
            _ => None,
        };
        if let Some((id, made)) = remembered {
            match self.hold_original(root, name, &made) {
                Remembered::Holds(synced) => {
                    return (Ok(RecoveredDraft::after(id, synced)), StageFate::Removed)
                }
                Remembered::Gone => {
                    kept.remove(name);
                }
                Remembered::Changed => {
                    kept.remove(name);
                    let taken = ChanError::PathAlreadyExists(name.to_string());
                    return (Err(taken), StageFate::Kept);
                }
            }
        }
        if let Err(error) = std::fs::create_dir_all(&self.drafts_dir) {
            let error = ChanError::io_with_context(
                error,
                format!(
                    "failed to create drafts directory {}",
                    self.drafts_dir.display()
                ),
            );
            return (Err(error), StageFate::Kept);
        }
        let to = Path::new(DRAFTS_DIR_NAME).join(name);
        #[cfg(all(unix, any(test, feature = "test-hooks")))]
        let _no_native = recovered_original_hooks::no_native(&self.drafts_dir)
            .then(crate::no_replace::native_off::scope);
        let placed = crate::no_replace::publish_sealed(
            staging,
            Path::new(leaf),
            Seal::Dir(fresh),
            root,
            &to,
            true,
        );
        match placed {
            Ok(SealedPublication::Placed(_)) => {}
            Ok(SealedPublication::NoNativeArm(_)) => {
                let path = self.drafts_dir.join(name);
                return (
                    Err(ChanError::NoReplaceUnsupported { path }),
                    StageFate::Removed,
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let taken = ChanError::PathAlreadyExists(name.to_string());
                return (Err(taken), StageFate::Kept);
            }
            Err(error) => {
                let error =
                    ChanError::io_with_context(error, format!("failed to publish draft `{name}`"));
                return (Err(error), StageFate::Removed);
            }
        }
        let synced = match self.hold_original(root, name, &stage.made) {
            Remembered::Holds(proven) => proven,
            Remembered::Gone | Remembered::Changed => Err(changed_while_kept(
                name,
                "its name no longer holds the draft published",
            )),
        };
        kept.insert(
            name.to_string(),
            Kept {
                id: stage.id.clone(),
                payload: KeptPayload::Original {
                    original: stage.original.clone(),
                    made: Box::new(stage.made),
                },
            },
        );
        (
            Ok(RecoveredDraft::after(stage.id.clone(), synced)),
            StageFate::Moved,
        )
    }

    /// What the draft `name` under the store root `root` holds, for a
    /// recovered original whose stage made `made`: `Gone` as
    /// [`hold`](Self::hold) answers it; `Changed` where `Drafts` or the
    /// draft's name holds anything but a directory, where the draft's
    /// directory is not the one staged, where its marker, `draft.md` or
    /// `original.bin`, each opened once by its name without following a link,
    /// is not the file staged, or where a look at each name
    /// ([`still_named`]) does not find those directories and files, each
    /// file unwritten since it was staged.
    ///
    /// Otherwise `Holds`, with what proving the draft answered:
    /// `original.bin`, `draft.md` and the marker are synced through those
    /// handles, then the publication's directories
    /// ([`sync_published`](Self::sync_published)), and then each name is
    /// looked at again and must still hold them, each file unwritten. The
    /// first failure, or the first name that changed, is the error.
    fn hold_original(&self, root: &cap_std::fs::Dir, name: &str, made: &StagedFiles) -> Remembered {
        let (drafts_node, drafts) = match remembered_dir(root, DRAFTS_DIR_NAME) {
            Ok(named) => named,
            Err(found) => return found,
        };
        let (draft_node, draft) = match remembered_dir(&drafts, name) {
            Ok(named) => named,
            Err(found) => return found,
        };
        if draft_node != made.dir {
            return Remembered::Changed;
        }
        let (Some(marker), Some(note), Some(original)) = (
            file_staged(&draft, drafts::WORKSPACE_ID_FILE, made.marker),
            file_staged(&draft, ORIGINAL_NOTE_LEAF, made.note),
            file_staged(&draft, ORIGINAL_LEAF, made.original),
        ) else {
            return Remembered::Changed;
        };
        let files = [
            (drafts::WORKSPACE_ID_FILE, &marker),
            (ORIGINAL_NOTE_LEAF, &note),
            (ORIGINAL_LEAF, &original),
        ];
        let dirs = (drafts_node, draft_node);
        if still_named(root, name, dirs, &draft, &files).is_err() {
            return Remembered::Changed;
        }
        let dir = self.drafts_dir.join(name);
        let proven = sync_file_handle(&original.file)
            .and_then(|()| {
                self.sync_at(Durable::Primary, &dir.join(ORIGINAL_NOTE_LEAF), || {
                    sync_file_handle(&note.file)
                })
            })
            .and_then(|()| {
                self.sync_at(
                    Durable::Marker,
                    &dir.join(drafts::WORKSPACE_ID_FILE),
                    || sync_file_handle(&marker.file),
                )
            })
            .and_then(|()| self.sync_published(root, &draft, name))
            .and_then(|()| still_named(root, name, dirs, &draft, &files));
        Remembered::Holds(proven)
    }

    /// Prove again, verify-only, that the draft `name` holds `payload` under
    /// the lifetime ID `id`, as this store object kept it
    /// ([`keep_recovered`](Self::keep_recovered)) or published it
    /// ([`publish_original`](Self::publish_original)), and say whether this
    /// call proved it durable. Nothing is created, written, renamed or
    /// removed, at the name or any other, and the remembered drafts are left
    /// as they are: nothing is forgotten and nothing is added.
    ///
    /// A standalone store, an invalid name and, for a text, an invalid or
    /// protected primary name are the errors `keep_recovered` answers for
    /// them. Every other refusal is [`RecoveredDraft::Unproven`] with `id`,
    /// its error naming why: a name gone or changed, another ID or payload, a
    /// draft this store object did not publish, or a sync that failed.
    ///
    /// - For an original, its `original.bin` is read first, with no lock of
    ///   this store held ([`rehash`](Self::rehash)), so no keep and no
    ///   publication waits behind the read. Then, under the remembered drafts
    ///   and the serial, the name must be remembered under `id` for an
    ///   original with the same note, length and SHA-256, the file read must
    ///   be the one its stage made, unchanged (node, length, modification and
    ///   change time), and the draft must hold what
    ///   [`hold_original`](Self::hold_original) proves.
    /// - For an original proved unread ([`RecoveredPayload::OriginalUnread`]),
    ///   no byte of it is read: under the remembered drafts and the serial,
    ///   the name must be remembered under `id` for an original with the same
    ///   note, length and SHA-256, and the draft must hold what
    ///   [`hold_original`](Self::hold_original) proves, the very files its
    ///   stage made, each unwritten since, synced.
    /// - For a text, under the remembered drafts, the name must be remembered
    ///   under `id` for a text, and the draft must hold what a keep proves of
    ///   a remembered name ([`remembered`](Self::remembered), which takes the
    ///   serial itself).
    pub(crate) fn reprove(
        &self,
        name: &str,
        id: &str,
        payload: RecoveredPayload<'_>,
    ) -> Result<RecoveredDraft> {
        if self.mode != StoreMode::Workspace {
            return Err(ChanError::Io(
                "standalone drafts have no workspace lifetime ID".into(),
            ));
        }
        drafts::validate_name(name)?;
        let proven = match payload {
            RecoveredPayload::Text {
                primary_leaf,
                content,
            } => {
                drafts::validate_name(primary_leaf)?;
                if primary_leaf.eq_ignore_ascii_case(drafts::WORKSPACE_ID_FILE) {
                    return Err(ChanError::ProtectedPath(primary_leaf.to_string()));
                }
                self.reprove_text(name, primary_leaf, id, content)
            }
            RecoveredPayload::Original { note, size, sha256 } => {
                let original = OriginalPayload {
                    note: note.to_string(),
                    len: size,
                    sha256,
                };
                self.reprove_original(name, id, &original)
            }
            RecoveredPayload::OriginalUnread { note, size, sha256 } => {
                let original = OriginalPayload {
                    note: note.to_string(),
                    len: size,
                    sha256,
                };
                self.open_root()
                    .and_then(|root| self.prove_published(&root, name, id, &original, None))
            }
        };
        Ok(RecoveredDraft::after(id.to_string(), proven))
    }

    /// The text arm of [`reprove`](Self::reprove): `Ok` where the draft is
    /// proven, otherwise the error naming why not.
    fn reprove_text(&self, name: &str, primary_leaf: &str, id: &str, content: &str) -> Result<()> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(
            kept.get(name),
            Some(Kept {
                id: kept_id,
                payload: KeptPayload::Text,
            }) if kept_id == id
        ) {
            return Err(not_remembered(name, "a text"));
        }
        match self.remembered(name, primary_leaf, id, content)? {
            Remembered::Holds(proven) => proven,
            Remembered::Gone => Err(changed_while_kept(name, "nothing has its name")),
            Remembered::Changed => Err(changed_while_kept(
                name,
                "its name no longer holds the draft kept",
            )),
        }
    }

    /// The original arm of [`reprove`](Self::reprove), `original` being the
    /// payload asked for: `Ok` where the draft is proven, otherwise the
    /// error naming why not.
    fn reprove_original(&self, name: &str, id: &str, original: &OriginalPayload) -> Result<()> {
        let root = self.open_root()?;
        // The handle stays open through the comparison below, so the
        // identity read from it is of the file read, whatever has its name.
        let (_read, rehashed) = self.rehash(&root, name, original)?;
        self.prove_published(&root, name, id, original, Some(&rehashed))
    }

    /// The half of an original's proof again ([`reprove`](Self::reprove))
    /// taken under the remembered drafts and the serial, `root` being the
    /// store root, `original` the payload asked for and `read`, where the
    /// proof read the draft's `original.bin`, the identity read from that
    /// file: the name must be remembered under `id` for an original with the
    /// same note, length and SHA-256, the file read must be the one its stage
    /// made, unchanged, and the draft must hold what
    /// [`hold_original`](Self::hold_original) proves. `Ok` where the draft
    /// is proven, otherwise the error naming why not.
    fn prove_published(
        &self,
        root: &cap_std::fs::Dir,
        name: &str,
        id: &str,
        original: &OriginalPayload,
        read: Option<&FileId>,
    ) -> Result<()> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let _serial = self.serial();
        let made = match kept.get(name) {
            Some(Kept {
                id: kept_id,
                payload:
                    KeptPayload::Original {
                        original: kept_original,
                        made,
                    },
            }) if kept_id == id && kept_original == original => made,
            _ => return Err(not_remembered(name, "this original")),
        };
        if read.is_some_and(|read| !made.original.same_file_unchanged(read)) {
            return Err(changed_while_kept(
                name,
                "the `original.bin` read is not the file its stage made, unchanged",
            ));
        }
        match self.hold_original(root, name, made) {
            Remembered::Holds(proven) => proven,
            Remembered::Gone => Err(changed_while_kept(name, "nothing has its name")),
            Remembered::Changed => Err(changed_while_kept(
                name,
                "its name no longer holds the draft published",
            )),
        }
    }

    /// Read the `original.bin` of the draft `name` under the store root
    /// `root` whole, for [`reprove`](Self::reprove), with no lock of this
    /// store held: `Drafts` and the draft's directory are each looked at by
    /// their name without following a link and opened as what that look saw,
    /// and the file is opened once in it without following a link and read
    /// through that handle from its first byte, by reads that name their
    /// offset, at most one byte past `original`'s length. It must hold
    /// exactly that many bytes, whose SHA-256 is `original`'s. The answer is
    /// the handle and the identity read from it once its bytes were read;
    /// anything else is the error, naming why.
    fn rehash(
        &self,
        root: &cap_std::fs::Dir,
        name: &str,
        original: &OriginalPayload,
    ) -> Result<(cap_std::fs::File, FileId)> {
        let absent = |found: Remembered| {
            let why = if matches!(found, Remembered::Gone) {
                "nothing has its name"
            } else {
                "its name holds no directory that can be read"
            };
            changed_while_kept(name, why)
        };
        let (_, drafts) = remembered_dir(root, DRAFTS_DIR_NAME).map_err(absent)?;
        let (_, draft) = remembered_dir(&drafts, name).map_err(absent)?;
        let reading = |error: std::io::Error| {
            ChanError::io_with_context(error, format!("read `{ORIGINAL_LEAF}` of draft `{name}`"))
        };
        let not_regular = || changed_while_kept(name, "its `original.bin` is not a regular file");
        let file = match open_regular(&draft, ORIGINAL_LEAF) {
            Ok(Some(file)) => cap_std::fs::File::from_std(file),
            Ok(None) => return Err(not_regular()),
            Err(error) => return Err(reading(error)),
        };
        let limit = original.len.saturating_add(1);
        let size = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut chunk = vec![0u8; size.min(crate::workspace::BINARY_STREAM_CHUNK_SIZE)];
        let mut digest = Sha256::new();
        let mut read = 0u64;
        while read < limit {
            let want =
                usize::try_from(limit - read).map_or(chunk.len(), |room| room.min(chunk.len()));
            let got = match fs_ops::read_at(&file, &mut chunk[..want], read) {
                Ok(0) => break,
                Ok(got) => got,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(reading(error)),
            };
            digest.update(&chunk[..got]);
            #[cfg(any(test, feature = "test-hooks"))]
            if read == 0 {
                recovered_original_hooks::run(
                    &self.drafts_dir,
                    name,
                    recovered_original_hooks::Step::Rehashed,
                );
            }
            read += got as u64;
        }
        if read != original.len {
            return Err(changed_while_kept(
                name,
                &format!("its `original.bin` does not hold {} bytes", original.len),
            ));
        }
        if <[u8; 32]>::from(digest.finalize()) != original.sha256 {
            return Err(changed_while_kept(
                name,
                "its `original.bin` does not hold the bytes published",
            ));
        }
        let meta = file.metadata().map_err(reading)?;
        let Some(id) = file_identity::file_of_open(&file, &meta).map_err(reading)? else {
            return Err(not_regular());
        };
        Ok((file, id))
    }

    /// Hold `name` for one create.
    fn reserve(&self, name: &str) -> Result<Reservation<'_>> {
        let _serial = self.serial();
        let mut reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        if reserved.contains(name) || self.name_held(name) {
            return Err(ChanError::PathAlreadyExists(name.to_string()));
        }
        reserved.insert(name.to_string());
        Ok(Reservation {
            store: self,
            name: name.to_string(),
        })
    }

    /// Whether the drafts directory holds an entry under `name`, whatever
    /// the entry is, asked of the filesystem by that name without following
    /// a link. A case-insensitive filesystem answers for every spelling of
    /// an entry's name.
    fn name_held(&self, name: &str) -> bool {
        std::fs::symlink_metadata(self.drafts_dir.join(name)).is_ok()
    }

    /// Write a draft's marker (a workspace store's) and its primary file
    /// into the staging `entry`.
    fn stage(&self, entry: &Path, primary_leaf: &str, content: &str) -> Result<Option<String>> {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::draft_hold::reached(&self.drafts_dir, crate::draft_hold::DIRECTORY_MADE, entry)?;
        let id = if self.mode == StoreMode::Workspace {
            Some(self.write_marker(entry)?)
        } else {
            None
        };
        #[cfg(any(test, feature = "test-hooks"))]
        crate::draft_hold::reached(&self.drafts_dir, crate::draft_hold::MARKER_WRITTEN, entry)?;
        fs_ops::atomic_write(&entry.join(primary_leaf), content.as_bytes())?;
        #[cfg(any(test, feature = "test-hooks"))]
        crate::draft_hold::reached(&self.drafts_dir, crate::draft_hold::PRIMARY_WRITTEN, entry)?;
        Ok(id)
    }

    /// Move the staging `entry` to `Drafts/<name>` by one publication that
    /// refuses an existing destination (`no_replace::publish`), then run
    /// `settle` with the store root and the lifetime ID `id`, still under
    /// the serial lock, to make the draft durable. An error is a publication
    /// that did not happen; once it did, the answer is [`Published`] with
    /// what `settle` answered. The staged files are closed by now, which a
    /// Windows move of their directory needs.
    fn publish(
        &self,
        entry: &Path,
        name: &str,
        id: Option<String>,
        settle: impl FnOnce(&cap_std::fs::Dir, Option<&str>) -> Result<()>,
    ) -> Result<Published> {
        let _serial = self.serial();
        std::fs::create_dir_all(&self.drafts_dir).map_err(|error| {
            ChanError::io_with_context(
                error,
                format!(
                    "failed to create drafts directory {}",
                    self.drafts_dir.display()
                ),
            )
        })?;
        let root = self.open_root()?;
        let staged =
            Path::new(STAGING_DIR_NAME).join(entry.file_name().ok_or(ChanError::PathEmpty)?);
        let published = Path::new(DRAFTS_DIR_NAME).join(name);
        let stage = crate::no_replace::PrivateStage::claimed(&staged);
        crate::no_replace::publish(&root, stage, &published).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                ChanError::PathAlreadyExists(name.to_string())
            } else {
                ChanError::io_with_context(error, format!("failed to publish draft `{name}`"))
            }
        })?;
        let synced = settle(&root, id.as_deref());
        Ok(Published { id, synced })
    }

    /// Sync what publishing the draft `name` under the store root `root`
    /// changed ([`sync_published`](Self::sync_published)), through the
    /// draft's directory opened by its name.
    fn sync_new(&self, root: &cap_std::fs::Dir, name: &str) -> Result<()> {
        let draft = root
            .open_dir(Path::new(DRAFTS_DIR_NAME).join(name))
            .map_err(|error| {
                ChanError::io_with_context(
                    error,
                    format!("failed to open published draft `{name}`"),
                )
            })?;
        self.sync_published(root, &draft, name)
    }

    /// The store root as a directory handle.
    fn open_root(&self) -> Result<cap_std::fs::Dir> {
        cap_std::fs::Dir::open_ambient_dir(&self.root_canon, cap_std::ambient_authority()).map_err(
            |error| {
                ChanError::io_with_context(
                    error,
                    format!(
                        "failed to open drafts store root {}",
                        self.root_canon.display()
                    ),
                )
            },
        )
    }

    /// Sync what publishing `draft`, the directory `Drafts/<name>` under
    /// `root`, changed, each directory after what it holds: the draft's own
    /// directory, where an install made the draft's entries after the
    /// directory itself; `Drafts`, which holds the draft's name; the staging
    /// directory, which held the draft before; and the store root, which
    /// holds the names of both, made by a store's first create. The first
    /// failure is the answer and nothing after it is synced. Off Unix a
    /// directory sync is no call.
    fn sync_published(
        &self,
        root: &cap_std::fs::Dir,
        draft: &cap_std::fs::Dir,
        name: &str,
    ) -> Result<()> {
        self.sync_at(Durable::Draft, &self.drafts_dir.join(name), || {
            fs_ops::sync_dir_handle(draft)
        })?;
        self.sync_at(Durable::Drafts, &self.drafts_dir, || {
            fs_ops::sync_dir(&self.drafts_dir)
        })?;
        self.sync_at(Durable::Staging, &self.staging_dir, || {
            fs_ops::sync_dir(&self.staging_dir)
        })?;
        self.sync_at(Durable::Root, &self.root_canon, || {
            fs_ops::sync_dir_handle(root)
        })
    }

    /// Run `sync`, which syncs `path`, once the test seam's step for `point`
    /// has run, so that a test reads the order of the syncs and fails one.
    fn sync_at(
        &self,
        point: Durable,
        path: &Path,
        sync: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::draft_hold::reached(&self.drafts_dir, point.step(), path)?;
        #[cfg(not(any(test, feature = "test-hooks")))]
        let _ = (point, path);
        sync()
    }

    /// Create an empty draft directory by name, materializing `Drafts/`
    /// lazily. A workspace store writes its lifetime marker into it. Until a
    /// primary file exists the directory lists as a broken draft, so a draft
    /// for a person is created whole through `create_draft`.
    pub fn create_draft_dir(&self, name: &str) -> Result<DraftRef> {
        let _serial = self.serial();
        let created = drafts::create_dir(&self.drafts_dir, name)?;
        if self.mode == StoreMode::Workspace {
            if let Err(error) = self.write_new_id(&created.abs) {
                let _ = std::fs::remove_dir_all(&created.abs);
                return Err(error);
            }
        }
        Ok(created)
    }

    /// Durable identity for a workspace draft; clients use it only to
    /// reject stale writes after a name is discarded and reused.
    pub fn draft_id(&self, name: &str) -> Result<String> {
        if self.mode != StoreMode::Workspace {
            return Err(ChanError::Io(
                "standalone drafts have no workspace lifetime ID".into(),
            ));
        }
        drafts::workspace_id(&self.drafts_dir, name)
    }

    /// Atomically write the draft's primary file (`draft.md`, or the
    /// diagram's `<name>.excalidraw`). `file_name` is a bare leaf; the
    /// draft directory must already exist so a write cannot resurrect a
    /// concurrently discarded draft.
    pub fn write_primary(&self, name: &str, file_name: &str, content: &str) -> Result<()> {
        drafts::validate_name(name)?;
        drafts::validate_name(file_name)?;
        let _serial = self.serial();
        let dir = self.drafts_dir.join(name);
        if self.mode == StoreMode::Workspace {
            self.draft_id(name)?;
            if file_name.eq_ignore_ascii_case(drafts::WORKSPACE_ID_FILE) {
                return Err(ChanError::ProtectedPath(file_name.to_string()));
            }
        }
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(ChanError::Io(format!(
                    "draft `{name}` is not a directory at {}",
                    dir.display()
                )))
            }
            Err(e) => {
                return Err(ChanError::io_with_context(
                    e,
                    format!("draft `{name}` is not available at {}", dir.display()),
                ))
            }
        }
        fs_ops::atomic_write(&dir.join(file_name), content.as_bytes())
    }

    /// Enumerate drafts, sorted by name. Empty when `Drafts/` does not
    /// exist yet.
    pub fn list(&self) -> Result<Vec<DraftRef>> {
        drafts::list(&self.drafts_dir)
    }

    /// Inspect one draft's shape (file/dir counts, attachments).
    pub fn inspect(&self, name: &str) -> Result<DraftInspection> {
        if self.mode == StoreMode::Workspace {
            drafts::inspect_workspace(&self.drafts_dir, name)
        } else {
            drafts::inspect(&self.drafts_dir, name)
        }
    }

    /// Inspect every draft and report non-fatal problems.
    pub fn preflight(&self) -> Result<Vec<DraftIssue>> {
        if self.mode == StoreMode::Workspace {
            drafts::preflight_workspace(&self.drafts_dir)
        } else {
            drafts::preflight(&self.drafts_dir)
        }
    }

    /// Move a draft into this store's trash as a first-class flat entry
    /// labeled `Drafts/<name>`, so it lists, restores to its original
    /// place, and expires like any other soft delete.
    pub fn discard(&self, name: &str) -> Result<()> {
        let _serial = self.serial();
        self.sweep_locked();
        drafts::discard_labeled(&self.drafts_dir, &self.trash_dir, name, TRASH_LABEL)
    }

    /// Discard by name only while a workspace draft has no readable identity.
    /// A healthy draft must use its ID and the server's lifecycle boundary.
    pub(crate) fn discard_broken(&self, name: &str) -> Result<()> {
        let _serial = self.serial();
        match self.draft_id(name) {
            Err(ChanError::DraftBroken { .. }) => {}
            Ok(_) | Err(ChanError::NotFound(_)) => {
                return Err(crate::draft_files::stale_draft(name));
            }
            Err(error) => return Err(error),
        }
        self.sweep_locked();
        drafts::discard_labeled(&self.drafts_dir, &self.trash_dir, name, TRASH_LABEL)
    }

    /// Promote a draft to a facade-resolved destination. `target` and
    /// `target_rel` come from `MiniWorkspace::resolve_write_target`, which
    /// opened the target's parent through the facade's capability: this
    /// store applies the shared promotion semantics (no-clobber, merge
    /// preflight, atomic staging) through that handle and deliberately does
    /// no path resolution of its own. The whole promotion runs under this
    /// store's serial. A registered workspace promotes in separate calls
    /// instead (`Workspace::plan_promotion` and the calls after it), and
    /// takes the serial only to scan and to retire the draft.
    pub fn promote_to(
        &self,
        name: &str,
        target: &drafts::PromotionTarget,
        target_rel: &str,
    ) -> Result<DraftPromoteReport> {
        let _serial = self.serial();
        let scan = if self.mode == StoreMode::Workspace {
            drafts::scan_workspace_draft(&self.drafts_dir, name)?.retiring_into(&self.staging_dir)
        } else {
            drafts::scan_draft(&self.drafts_dir, name)?
        };
        drafts::promote_scanned(scan, target, target_rel)
    }

    /// Scan a workspace draft for a promotion that works in separate calls,
    /// under this store's serial for the scan alone: the draft as a
    /// promotion scans it, set to retire into this store's staging, and the
    /// identity of each of its entries, which the promotion compares once
    /// it has copied them. With `lifetime_id` the draft must still be that
    /// lifetime, or it is `StaleDraft`.
    pub(crate) fn scan_for_promotion(
        &self,
        name: &str,
        lifetime_id: Option<&str>,
    ) -> Result<(drafts::DraftScan, drafts::TreeIdentities)> {
        let _serial = self.serial();
        if let Some(id) = lifetime_id {
            drafts::ensure_lifetime(&self.drafts_dir, name, id)?;
        }
        let scan =
            drafts::scan_workspace_draft(&self.drafts_dir, name)?.retiring_into(&self.staging_dir);
        let identities = drafts::draft_identities(&scan)?;
        Ok((scan, identities))
    }

    /// Retire the draft a promotion scanned ([`Self::scan_for_promotion`])
    /// and published at `target_rel`, under this store's serial. The
    /// draft's name must still hold the lifetime `lifetime_id`, the one the
    /// promotion planned with: the serial was free since the scan, and a
    /// draft discarded meanwhile leaves its name to another, which is not
    /// this promotion's to remove. Anything else at the name is left
    /// untouched and answered `StaleDraft`.
    ///
    /// The draft's entries are then read where it is
    /// ([`drafts::draft_identities`]) and must be exactly `planned`, the
    /// identities the scan read, each unchanged. A draft that changed, or
    /// that cannot be read whole, is kept at its name ([`Retirement::Kept`])
    /// with nothing of it moved, so no death of this process after a move
    /// can leave the change in staging, where a later open's sweep would
    /// remove it.
    ///
    /// An unchanged draft goes into staging by one rename, which takes it
    /// out of reach of every writer that works by its path; a rename that
    /// fails is `DraftBroken` with the draft where it was. A writer by its
    /// path can still change it up to the rename, so there its entries are
    /// compared with `planned` once more ([`drafts::retired_unchanged`]),
    /// and equal, it is removed: [`Retirement::Removed`]. Otherwise nothing
    /// of it is removed: it is kept at its name, or where something took the
    /// name meanwhile, an empty folder included, at the first free
    /// `<name>-kept`, `<name>-kept-1` and so on, each by
    /// `no_replace::move_to_visible`, which refuses a name something has
    /// (without the native call, by the look and rename that module
    /// describes). A draft no move places stays in staging under a name no
    /// sweep removes ([`Self::keep_in_staging`]), or where that rename fails
    /// too, at its stamped name, and the answer is `DraftBroken` naming
    /// where it is.
    pub(crate) fn retire_promoted(
        &self,
        scan: &drafts::DraftScan,
        lifetime_id: &str,
        planned: &drafts::TreeIdentities,
        target_rel: &str,
    ) -> Result<Retirement> {
        let _serial = self.serial();
        let name = &scan.inspection().name;
        drafts::ensure_lifetime(&self.drafts_dir, name, lifetime_id)?;
        if !drafts::draft_identities(scan).is_ok_and(|identities| identities == *planned) {
            return Ok(kept_changed(name, name.clone()));
        }
        let retired = drafts::retire_to_staging(scan, &self.staging_dir, target_rel)?;
        if drafts::retired_unchanged(scan, &retired, planned) {
            drafts::remove_retired(scan, &retired);
            return Ok(Retirement::Removed);
        }
        match self.move_back(name, &retired) {
            Ok(kept) => Ok(kept_changed(name, kept)),
            Err(error) => {
                let at = match self.keep_in_staging(name, &retired) {
                    Ok(kept) => kept,
                    Err(keep_error) => {
                        tracing::warn!(
                            draft = %name,
                            retired = %retired.display(),
                            error = %keep_error,
                            "a changed draft no move placed keeps its stamped name in staging"
                        );
                        retired
                    }
                };
                Err(ChanError::DraftBroken {
                    name: name.clone(),
                    message: format!(
                        "saved to {target_rel}, but the draft changed before its retirement and \
                         stays at {}: {error}",
                        at.display()
                    ),
                })
            }
        }
    }

    /// Rename `retired`, the staging entry of the changed draft `name` that
    /// no move gave a name in `Drafts/` again ([`Self::retire_promoted`]),
    /// inside staging to `<name>.kept`, or where an earlier draft has that,
    /// the first free `<name>.kept-1`, `<name>.kept-2` and so on, by a move
    /// that replaces nothing, sync staging, and answer the new path.
    ///
    /// The sweep of every later open removes a staging entry once the stamp
    /// in its name ([`drafts::staging_entry`]) is an hour old. This entry
    /// holds the only copy of a change, so its name ends in no stamp, and
    /// no sweep ever removes it.
    fn keep_in_staging(&self, name: &str, retired: &Path) -> std::io::Result<PathBuf> {
        let staging =
            cap_std::fs::Dir::open_ambient_dir(&self.staging_dir, cap_std::ambient_authority())?;
        let from = Path::new(retired.file_name().ok_or(std::io::ErrorKind::NotFound)?);
        let mut refused = 0;
        for n in 0u32.. {
            let kept = match n {
                0 => format!("{name}.kept"),
                n => format!("{name}.kept-{n}"),
            };
            if staging.symlink_metadata(&kept).is_ok() {
                continue;
            }
            match crate::no_replace::move_to_visible(&staging, from, &staging, Path::new(&kept)) {
                Ok(()) => {
                    if let Err(error) = fs_ops::sync_dir(&self.staging_dir) {
                        tracing::warn!(
                            dir = %self.staging_dir.display(),
                            %error,
                            "the rename that kept a changed draft in staging is not synced"
                        );
                    }
                    return Ok(self.staging_dir.join(kept));
                }
                // Another program took the name after the look found it free.
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists
                        && refused + 1 < KEPT_NAME_PICKS =>
                {
                    refused += 1;
                }
                Err(error) => return Err(error),
            }
        }
        Err(std::io::ErrorKind::AlreadyExists.into())
    }

    /// Give `retired`, the staging entry of the draft `name`, a name in
    /// `Drafts/` again ([`Self::retire_promoted`]) and answer that name.
    /// The error is the last move's.
    fn move_back(&self, name: &str, retired: &Path) -> Result<String> {
        let root = self.open_root()?;
        let leaf = retired.file_name().ok_or(ChanError::PathEmpty)?;
        let from = Path::new(STAGING_DIR_NAME).join(leaf);
        let place = |to: &str| {
            crate::no_replace::move_to_visible(
                &root,
                &from,
                &root,
                &Path::new(DRAFTS_DIR_NAME).join(to),
            )
        };
        let mut refused = match place(name) {
            Ok(()) => return Ok(self.synced_back(name.to_string())),
            Err(error) => error,
        };
        for _ in 0..KEPT_NAME_PICKS {
            let kept = self.first_free_name(&format!("{name}-kept"), |candidate| {
                self.name_held(candidate)
            })?;
            match place(&kept) {
                Ok(()) => return Ok(self.synced_back(kept)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => refused = error,
                Err(error) => return Err(error.into()),
            }
        }
        Err(refused.into())
    }

    /// Sync `Drafts`, which now holds the kept draft's name, and staging,
    /// which held it, so that on Unix the name survives a crash. A sync that
    /// fails is a warning: the draft has its name either way.
    fn synced_back(&self, kept: String) -> String {
        for dir in [&self.drafts_dir, &self.staging_dir] {
            if let Err(error) = fs_ops::sync_dir(dir) {
                tracing::warn!(
                    dir = %dir.display(),
                    %error,
                    "the move that kept a changed draft is not synced"
                );
            }
        }
        kept
    }

    /// List trash entries, newest first, after a lazy sweep.
    pub fn trash_list(&self) -> Result<Vec<TrashEntry>> {
        self.sweep_expired();
        trash::list(&self.trash_dir)
    }

    /// Restore a trash entry to its original place under the store root
    /// (`Drafts/<name>`). Refuses with `TrashOccupied` when a live draft
    /// already sits there.
    pub fn trash_restore(&self, id: &str) -> Result<trash::RestoredEntry> {
        let _serial = self.serial();
        self.sweep_locked();
        let restored = trash::restore(&self.trash_dir, &self.root_canon, &self.root_canon, id)?;
        if self.mode == StoreMode::Workspace {
            let path = self.root_canon.join(&restored.rel_path);
            match std::fs::remove_file(path.join(drafts::WORKSPACE_ID_FILE)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            self.write_new_id(&path)?;
        }
        Ok(restored)
    }

    /// Permanently delete one trash entry.
    pub fn trash_purge(&self, id: &str) -> Result<()> {
        let _serial = self.serial();
        self.sweep_locked();
        trash::purge_one(&self.trash_dir, id)
    }

    /// Permanently delete every trash entry except the ones holding the
    /// only copy of a draft, which stay until purged by id with
    /// `trash_purge`. The report counts both.
    pub fn trash_empty(&self) -> Result<TrashEmptyReport> {
        let _serial = self.serial();
        trash::purge_all(&self.trash_dir)
    }

    /// Lazy GC of expired trash entries (30-day retention, shared
    /// constant). Best-effort: a corrupt trash dir must never block a
    /// draft operation. Runs on open and on every mutating trash path;
    /// no background thread, matching the sync-only rule.
    pub fn sweep_expired(&self) {
        let _serial = self.serial();
        self.sweep_locked();
    }

    fn sweep_locked(&self) {
        let _ = trash::sweep_expired(&self.trash_dir, TRASH_RETENTION_SECS);
    }

    fn serial(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_serial
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Write a fresh lifetime marker into `dir` and return its ID.
    fn write_marker(&self, dir: &Path) -> Result<String> {
        let id = mint_draft_id();
        fs_ops::atomic_write(
            &dir.join(drafts::WORKSPACE_ID_FILE),
            format!("{id}\n").as_bytes(),
        )?;
        Ok(id)
    }

    fn write_new_id(&self, dir: &Path) -> Result<()> {
        self.write_marker(dir)?;
        fs_ops::sync_dir(&self.drafts_dir)?;
        Ok(())
    }
}

/// A non-secret `v1:` identity. Timestamp, PID and a process counter make
/// creation order distinct; RandomState supplies process entropy, and the
/// existing SHA-256 dependency folds the components into fixed-length text.
fn mint_draft_id() -> String {
    use std::hash::{BuildHasher, Hasher};

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let sequence = NEXT_DRAFT_ID.fetch_add(1, Ordering::Relaxed);
    let mut process_entropy = std::collections::hash_map::RandomState::new().build_hasher();
    process_entropy.write_u128(nanos);
    process_entropy.write_u32(pid);
    process_entropy.write_u64(sequence);
    let mut digest = Sha256::new();
    digest.update(nanos.to_le_bytes());
    digest.update(pid.to_le_bytes());
    digest.update(sequence.to_le_bytes());
    digest.update(process_entropy.finish().to_le_bytes());
    format!("v1:{:x}", digest.finalize())
}

/// The regular file `leaf` of `dir`, opened by that name alone, when it holds
/// exactly `expected`, with what a look at the name without following a link
/// saw before the open; the file opened must be the one that look saw.
/// `None` otherwise, also where the name holds no regular file or the file
/// cannot be read; its bytes are read only when its length is `expected`'s.
fn file_holding(dir: &cap_std::fs::Dir, leaf: &str, expected: impl AsRef<[u8]>) -> Option<Held> {
    use std::io::Read;
    let expected = expected.as_ref();
    let seen = file_identity::file_at(dir, OsStr::new(leaf)).ok()??;
    let file = cap_std::fs::File::from_std(open_regular(dir, leaf).ok()??);
    if file_identity::node_of(&file).ok()? != seen.node() {
        return None;
    }
    let mut file = file.into_std();
    let len = u64::try_from(expected.len()).ok()?;
    if file.metadata().ok()?.len() != len {
        return None;
    }
    let mut held = Vec::with_capacity(expected.len());
    file.by_ref()
        .take(len.saturating_add(1))
        .read_to_end(&mut held)
        .ok()?;
    (held == expected).then_some(Held { file, seen })
}

/// The directory `leaf` of `parent`, looked at by that name without
/// following a link and opened as the directory that look saw, with its
/// identity. `Ok(None)` where the name holds anything else, or another
/// directory by the time it is opened; an absent name is
/// `ErrorKind::NotFound`.
fn named_dir(
    parent: &cap_std::fs::Dir,
    leaf: &str,
) -> std::io::Result<Option<(NodeId, cap_std::fs::Dir)>> {
    let leaf = OsStr::new(leaf);
    let Some(node) = file_identity::dir_at(parent, leaf)? else {
        return Ok(None);
    };
    Ok(file_identity::open_dir_at(parent, leaf, node)?.map(|dir| (node, dir)))
}

/// Whether the names of a kept draft still hold what its keep holds, each
/// looked at again without following a link: `Drafts` under the store root
/// `root` the directory `dirs.0`, the draft's name `name` in it the
/// directory `dirs.1`, of which `draft` is a handle, and each of `files` in
/// it, every file the draft holds (the marker and the primary of a text,
/// the marker, `draft.md` and `original.bin` of a recovered original), the
/// file the keep holds, unwritten since it was seen: the same file, length,
/// modification and change time. A name that holds anything else is the
/// error.
fn still_named(
    root: &cap_std::fs::Dir,
    name: &str,
    dirs: (NodeId, NodeId),
    draft: &cap_std::fs::Dir,
    files: &[(&str, &Held)],
) -> Result<()> {
    let looked = |error: std::io::Error| {
        ChanError::io_with_context(error, format!("look at draft `{name}` after its sync"))
    };
    let not_found = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let Some(drafts) =
        file_identity::pass_dir_at(root, OsStr::new(DRAFTS_DIR_NAME), dirs.0).map_err(looked)?
    else {
        return Err(changed_while_kept(
            name,
            "the drafts directory is not the one synced",
        ));
    };
    match file_identity::dir_at(&drafts, OsStr::new(name)) {
        Ok(Some(node)) if node == dirs.1 => {}
        Ok(_) => {
            return Err(changed_while_kept(
                name,
                "its directory is not the one synced",
            ))
        }
        Err(error) if not_found(&error) => {
            return Err(changed_while_kept(
                name,
                "its directory is not the one synced",
            ))
        }
        Err(error) => return Err(looked(error)),
    }
    for &(leaf, held) in files {
        let unchanged = match file_identity::file_at(draft, OsStr::new(leaf)) {
            Ok(now) => now == Some(held.seen),
            Err(error) if not_found(&error) => false,
            Err(error) => return Err(looked(error)),
        };
        if !unchanged {
            return Err(changed_while_kept(
                name,
                &format!("its file `{leaf}` is not the one synced, unwritten"),
            ));
        }
    }
    Ok(())
}

/// The directory `leaf` of `parent` for a remembered draft, as
/// [`named_dir`] finds it: `Gone` where nothing has the name, `Changed`
/// where anything else does or it cannot be read.
fn remembered_dir(
    parent: &cap_std::fs::Dir,
    leaf: &str,
) -> std::result::Result<(NodeId, cap_std::fs::Dir), Remembered> {
    match named_dir(parent, leaf) {
        Ok(Some(named)) => Ok(named),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(Remembered::Gone),
        Ok(None) | Err(_) => Err(Remembered::Changed),
    }
}

/// The regular file `leaf` of `dir`, opened once by that name without
/// following a link, when it is the file `staged` identifies, held with
/// `staged` as what was seen of it: whether the name still holds it
/// unwritten is [`still_named`]'s to tell. `None` otherwise.
fn file_staged(dir: &cap_std::fs::Dir, leaf: &str, staged: FileId) -> Option<Held> {
    let file = cap_std::fs::File::from_std(open_regular(dir, leaf).ok()??);
    if file_identity::node_of(&file).ok()? != staged.node() {
        return None;
    }
    Some(Held {
        file: file.into_std(),
        seen: staged,
    })
}

/// Create `leaf` in the stage directory `stage` for reading and writing,
/// refusing a name that is there.
fn create_staged(stage: &Path, leaf: &str) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(stage.join(leaf))
        .map_err(|error| {
            ChanError::io_with_context(
                error,
                format!("failed to create `{leaf}` in a recovered original's stage"),
            )
        })
}

/// Create `leaf` in the stage directory `stage` holding `bytes`, synced,
/// read back and closed ([`settle_staged`]).
fn write_staged(stage: &Path, leaf: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut file = create_staged(stage, leaf)?;
    file.write_all(bytes).map_err(|error| {
        ChanError::io_with_context(
            error,
            format!("failed to write `{leaf}` in a recovered original's stage"),
        )
    })?;
    settle_staged(
        file,
        &stage.join(leaf),
        bytes.len() as u64,
        Sha256::digest(bytes).into(),
    )
}

/// Sync `file`, just written at `path`, through its handle, then read it
/// back from its first byte through the same handle, by reads that name
/// their offset, at most one byte past `len`: it must hold `len` bytes whose
/// SHA-256 is `sha256`. The handle is closed on return.
fn settle_staged(file: std::fs::File, path: &Path, len: u64, sha256: [u8; 32]) -> Result<()> {
    let failed = |error: std::io::Error| {
        ChanError::io_with_context(error, format!("failed to settle {}", path.display()))
    };
    file.sync_all().map_err(failed)?;
    let file = cap_std::fs::File::from_std(file);
    let limit = len.saturating_add(1);
    let size = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut chunk = vec![0u8; size.min(crate::workspace::BINARY_STREAM_CHUNK_SIZE)];
    let mut digest = Sha256::new();
    let mut read = 0u64;
    while read < limit {
        let want = usize::try_from(limit - read).map_or(chunk.len(), |room| room.min(chunk.len()));
        match fs_ops::read_at(&file, &mut chunk[..want], read) {
            Ok(0) => break,
            Ok(got) => {
                digest.update(&chunk[..got]);
                read += got as u64;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(failed(error)),
        }
    }
    if read != len || <[u8; 32]>::from(digest.finalize()) != sha256 {
        return Err(ChanError::Io(format!(
            "{} does not read back as it was written",
            path.display()
        )));
    }
    Ok(())
}

/// Look at the complete stage directory `stage` in `staging_dir` and at each
/// of its files, once every handle that wrote them is closed, then sync the
/// directory and seal it.
fn seal_original(
    staging_dir: &Path,
    stage: &Path,
) -> Result<(StagedFiles, crate::no_replace::Manifest)> {
    let sealing = |error: std::io::Error| {
        ChanError::io_with_context(error, "failed to seal a recovered original's stage")
    };
    let unlike = |what: &str| ChanError::Io(format!("a recovered original's stage {what}"));
    let leaf = stage.file_name().ok_or(ChanError::PathEmpty)?;
    let staging = cap_std::fs::Dir::open_ambient_dir(staging_dir, cap_std::ambient_authority())
        .map_err(sealing)?;
    let made = {
        let dir = file_identity::dir_at(&staging, leaf)
            .map_err(sealing)?
            .ok_or_else(|| unlike("is not a directory"))?;
        let staged = file_identity::open_dir_at(&staging, leaf, dir)
            .map_err(sealing)?
            .ok_or_else(|| unlike("is not the directory made"))?;
        let file = |name: &str| {
            file_identity::file_at(&staged, OsStr::new(name))
                .map_err(sealing)?
                .ok_or_else(|| unlike(&format!("holds no regular file `{name}`")))
        };
        StagedFiles {
            dir,
            marker: file(drafts::WORKSPACE_ID_FILE)?,
            note: file(ORIGINAL_NOTE_LEAF)?,
            original: file(ORIGINAL_LEAF)?,
        }
    };
    fs_ops::sync_dir(stage)?;
    match crate::no_replace::seal(&staging, leaf).map_err(sealing)? {
        crate::no_replace::Seal::Dir(manifest) => Ok((made, manifest)),
        crate::no_replace::Seal::File(_) => Err(unlike("is not a directory")),
    }
}

/// The answer for a side that changed while a stage copied it: the file the
/// look opened was written or resized, or does not hold the look's bytes.
fn changed_while_copied() -> ChanError {
    ChanError::WriteConflict {
        current_mtime_ns: None,
    }
}

/// The answer for a kept draft whose names no longer hold what its keep
/// synced.
fn changed_while_kept(name: &str, what: &str) -> ChanError {
    ChanError::Io(format!("draft `{name}` changed while it was kept: {what}"))
}

/// The answer for a reproof of the draft `name` that this store object does
/// not remember publishing under the lifetime ID asked for, to hold `what`.
fn not_remembered(name: &str, what: &str) -> ChanError {
    ChanError::Io(format!(
        "draft `{name}` is not one this store published under that lifetime ID to hold {what}"
    ))
}

/// The retirement of the promoted draft `name` that changed after its
/// promotion read it and is kept as the draft `kept`.
fn kept_changed(name: &str, kept: String) -> Retirement {
    tracing::warn!(
        draft = %name,
        %kept,
        "a promoted draft changed after the promotion read it and is kept"
    );
    Retirement::Kept(kept)
}

/// Open `leaf` of `dir` for reading without following a final symlink and
/// without blocking on a FIFO put there; `None` when it is not a regular
/// file.
#[cfg(unix)]
fn open_regular(dir: &cap_std::fs::Dir, leaf: &str) -> std::io::Result<Option<std::fs::File>> {
    use rustix::fs::{openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = std::fs::File::from(openat(dir, leaf, flags, Mode::empty())?);
    Ok(file.metadata()?.is_file().then_some(file))
}

/// Open `leaf` of `dir` for reading; `None` unless the name, looked at
/// without following a link after the open, is the regular file opened.
#[cfg(not(unix))]
fn open_regular(dir: &cap_std::fs::Dir, leaf: &str) -> std::io::Result<Option<std::fs::File>> {
    use crate::file_identity::{file_at, node_of};
    let file = dir.open(leaf)?;
    let opened = node_of(&file)?;
    let named = file_at(dir, std::ffi::OsStr::new(leaf))?;
    Ok(named
        .is_some_and(|named| named.node() == opened)
        .then(|| file.into_std()))
}

/// Flush `file`'s contents and metadata through its handle. Off Unix nothing
/// is flushed: the handle is opened for reading, which Windows does not flush,
/// so its `Ok(())` says only that nothing failed, as `fs_ops::sync_file`'s
/// does there.
#[cfg(unix)]
fn sync_file_handle(file: &std::fs::File) -> Result<()> {
    file.sync_all()
        .map_err(|error| ChanError::io_with_context(error, "fsync draft file"))
}

#[cfg(not(unix))]
fn sync_file_handle(_file: &std::fs::File) -> Result<()> {
    Ok(())
}

/// Test seam for a recovered original
/// ([`crate::Workspace::stage_recovered_original`],
/// [`crate::Workspace::publish_recovered_original`],
/// [`crate::Workspace::reprove_recovered_draft`]): a hook at a named step of
/// a stage or a reproof, keyed by the workspace's drafts directory and the
/// path the step names ([`Step`]), which runs once, on the thread of the
/// call that reaches the step, and may block until the test releases it;
/// and a switch that takes the native rename away from one workspace's
/// publications. Compiled for this crate's tests and for downstream test
/// builds that enable `test-hooks`.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod recovered_original_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    use crate::Workspace;

    /// Where in a stage or a reproof a hook runs, and what path keys it.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Step {
        /// In [`Workspace::stage_recovered_original`], with the side's first
        /// chunk read through the look's handle and written into the stage,
        /// before the next read. Keyed by the side's path.
        Streamed,
        /// In [`Workspace::reprove_recovered_draft`], with the first chunk
        /// of the draft's `original.bin` read through the reproof's handle
        /// and no lock of the draft store held, before the next read. Keyed
        /// by the draft's name.
        Rehashed,
    }

    type Key = (PathBuf, String, Step);
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no call ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once when a call in `workspace` reaches `step` for `rel`:
    /// the side's path for [`Step::Streamed`], the draft's name for
    /// [`Step::Rehashed`].
    pub fn at(
        workspace: &Workspace,
        rel: &str,
        step: Step,
        hook: impl FnOnce() + Send + 'static,
    ) -> HookGuard {
        let key = (workspace.drafts_dir().to_path_buf(), rel.to_string(), step);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    pub(crate) fn run(drafts: &Path, rel: &str, step: Step) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(drafts.to_path_buf(), rel.to_string(), step));
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(unix)]
    static NO_NATIVE: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
        LazyLock::new(Default::default);

    /// Ends [`force_no_native`] when dropped.
    #[cfg(unix)]
    pub struct Guard(PathBuf);

    #[cfg(unix)]
    impl Drop for Guard {
        fn drop(&mut self) {
            NO_NATIVE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Make every publication of a recovered original in `workspace` find
    /// the native rename unavailable, as on a filesystem without it, until
    /// the guard drops, on the thread of each publication. Unix only, the
    /// one family with another arm for a publication to refuse.
    #[cfg(unix)]
    pub fn force_no_native(workspace: &Workspace) -> Guard {
        let drafts = workspace.drafts_dir().to_path_buf();
        NO_NATIVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(drafts.clone());
        Guard(drafts)
    }

    #[cfg(unix)]
    pub(crate) fn no_native(drafts: &Path) -> bool {
        NO_NATIVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(drafts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store() -> (TempDir, DraftStore) {
        let tmp = TempDir::new().unwrap();
        let store = DraftStore::open(&tmp.path().join("state")).unwrap();
        (tmp, store)
    }

    fn workspace_store() -> (TempDir, std::sync::Arc<DraftStore>) {
        let tmp = TempDir::new().unwrap();
        let store = DraftStore::open_workspace(&tmp.path().join("state")).unwrap();
        (tmp, std::sync::Arc::new(store))
    }

    /// The entries under the store's staging directory; none when it is
    /// absent.
    fn staged(store: &DraftStore) -> Vec<String> {
        match std::fs::read_dir(&store.staging_dir) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read the staging directory: {error}"),
        }
    }

    #[test]
    fn a_name_taken_while_its_draft_is_staged_refuses_the_publish() {
        let (_root, store) = workspace_store();
        let occupier = store.drafts_dir().join("untitled");
        let taken = occupier.clone();
        crate::draft_hold::on_step(
            store.drafts_dir(),
            crate::draft_hold::PRIMARY_WRITTEN,
            move |_| std::fs::create_dir_all(&taken),
        );

        let refused = store
            .create_draft("untitled", "draft.md", "# staged\n")
            .unwrap_err();

        assert!(
            matches!(refused, ChanError::PathAlreadyExists(ref name) if name == "untitled"),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read_dir(&occupier).unwrap().count(),
            0,
            "the publish replaced the empty directory that took its name"
        );
        assert_eq!(staged(&store), Vec::<String>::new());
        std::fs::remove_dir(&occupier).unwrap();
        store
            .create_draft("untitled", "draft.md", "# staged\n")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(occupier.join("draft.md")).unwrap(),
            "# staged\n"
        );
    }

    #[test]
    fn a_name_being_created_is_not_offered_again() {
        let (_root, store) = workspace_store();
        let offered = std::sync::Arc::new(Mutex::new(None));
        let (seen, asker) = (offered.clone(), store.clone());
        crate::draft_hold::on_step(
            store.drafts_dir(),
            crate::draft_hold::PRIMARY_WRITTEN,
            move |_| {
                let name = asker
                    .next_untitled_name()
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                *seen.lock().unwrap() = Some(name);
                Ok(())
            },
        );

        store.create_draft("untitled", "draft.md", "# x\n").unwrap();

        assert_eq!(offered.lock().unwrap().as_deref(), Some("untitled-1"));
    }

    #[test]
    fn a_create_that_unwinds_releases_its_name() {
        let (_root, store) = workspace_store();
        crate::draft_hold::on_step(
            store.drafts_dir(),
            crate::draft_hold::MARKER_WRITTEN,
            |_| panic!("an unwind inside a staged create"),
        );

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.create_draft("untitled", "draft.md", "# x\n")
        }));

        assert!(unwound.is_err());
        assert_eq!(store.next_untitled_name().unwrap(), "untitled");
    }

    /// The sync steps of a publication, in the order a store reaches them.
    const CHAIN: [crate::draft_hold::Step; 4] = [
        crate::draft_hold::DRAFT_SYNCING,
        crate::draft_hold::DRAFTS_SYNCING,
        crate::draft_hold::STAGING_SYNCING,
        crate::draft_hold::ROOT_SYNCING,
    ];

    /// One sync step a store reached: its name, the path it syncs, and the
    /// names in that path, sorted, when it is a directory.
    type Reached = (&'static str, PathBuf, Vec<String>);

    /// Arm each of `steps` once for `store` to record what reaches it.
    fn record(
        store: &DraftStore,
        steps: &[crate::draft_hold::Step],
    ) -> std::sync::Arc<Mutex<Vec<Reached>>> {
        let log = std::sync::Arc::new(Mutex::new(Vec::new()));
        for &step in steps {
            let log = log.clone();
            crate::draft_hold::on_step(store.drafts_dir(), step, move |path| {
                let mut names: Vec<String> = std::fs::read_dir(path)
                    .map(|entries| {
                        entries
                            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                names.sort();
                log.lock()
                    .unwrap()
                    .push((step.name(), path.to_path_buf(), names));
                Ok(())
            });
        }
        log
    }

    /// The names in `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A publication's first sync is the draft's own directory, whole by
    /// then, and `Drafts` comes after it, whether the draft was installed
    /// child by child (where the arm can be forced) or renamed.
    #[test]
    fn a_published_draft_has_its_own_directory_synced_before_drafts() {
        use crate::no_replace::hooks::{self, Arm, Point};
        let arms: &[Arm] = if cfg!(unix) {
            &[Arm::Link, Arm::Native]
        } else {
            &[Arm::Native]
        };
        for &arm in arms {
            let _arm = hooks::force(arm);
            let installed = std::rc::Rc::new(std::cell::Cell::new(false));
            if arm == Arm::Link {
                let installed = installed.clone();
                hooks::at(Point::InstallFile, move || {
                    installed.set(true);
                    Ok(())
                });
            }
            let (_root, store) = workspace_store();
            let log = record(&store, &CHAIN);

            store
                .create_draft("untitled", "draft.md", "# synced\n")
                .unwrap();

            assert_eq!(installed.get(), arm == Arm::Link, "{arm:?}: install arm");
            let log = log.lock().unwrap();
            let names: Vec<&str> = log.iter().map(|reached| reached.0).collect();
            assert_eq!(
                names.get(..2),
                Some(&["draft-syncing", "drafts-syncing"][..]),
                "{arm:?}: {log:?}"
            );
            assert_eq!(log[0].1, store.drafts_dir().join("untitled"), "{arm:?}");
            assert_eq!(
                log[0].2,
                [drafts::WORKSPACE_ID_FILE, "draft.md"],
                "{arm:?}: the draft's directory is synced before it is whole"
            );
        }
    }

    /// The first create of a store makes `Drafts` and the staging directory,
    /// whose names are in the store root, so the root is synced last, after
    /// both.
    #[test]
    fn the_first_draft_of_a_store_has_the_store_root_synced_after_drafts_and_staging() {
        let (_root, store) = workspace_store();
        assert!(!store.drafts_dir().exists());
        let log = record(&store, &CHAIN);

        store
            .create_draft("untitled", "draft.md", "# first\n")
            .unwrap();

        let log = log.lock().unwrap();
        let reached: Vec<(&str, &Path)> = log
            .iter()
            .map(|(step, path, _)| (*step, path.as_path()))
            .collect();
        let draft = store.drafts_dir().join("untitled");
        assert_eq!(
            reached,
            [
                ("draft-syncing", draft.as_path()),
                ("drafts-syncing", store.drafts_dir()),
                ("staging-syncing", store.staging_dir.as_path()),
                ("root-syncing", store.root_canon.as_path()),
            ]
        );
        assert_eq!(log[3].2, [DRAFTS_DIR_NAME, STAGING_DIR_NAME]);
    }

    /// A sync that fails at any of a publication's four steps is the create's
    /// error, in a workspace store and a standalone one alike, and leaves the
    /// draft published whole with nothing staged.
    #[test]
    fn a_sync_that_fails_after_the_publication_is_the_error_with_the_draft_whole() {
        for workspace in [true, false] {
            for step in CHAIN {
                let case = format!("{step} in a workspace store: {workspace}");
                let root = TempDir::new().unwrap();
                let state = root.path().join("state");
                let store = if workspace {
                    DraftStore::open_workspace(&state)
                } else {
                    DraftStore::open(&state)
                }
                .unwrap();
                let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                crate::draft_hold::on_step(store.drafts_dir(), step, {
                    let failed = failed.clone();
                    move |_| {
                        failed.store(true, Ordering::SeqCst);
                        Err(std::io::Error::other(format!("injected at {step}")))
                    }
                });

                let error = store
                    .create_draft("untitled", "draft.md", "# kept\n")
                    .unwrap_err();

                assert!(failed.load(Ordering::SeqCst), "{case}: never reached");
                assert!(
                    error.to_string().contains(&format!("injected at {step}")),
                    "{case}: {error:?}"
                );
                let draft = store.drafts_dir().join("untitled");
                let mut expected = vec!["draft.md"];
                if workspace {
                    expected.insert(0, drafts::WORKSPACE_ID_FILE);
                    store.draft_id("untitled").unwrap();
                }
                assert_eq!(names_in(&draft), expected, "{case}");
                assert_eq!(
                    std::fs::read_to_string(draft.join("draft.md")).unwrap(),
                    "# kept\n",
                    "{case}"
                );
                assert_eq!(staged(&store), Vec::<String>::new(), "{case}");
            }
        }
    }

    /// Every sync step of a kept recovery whose remembered draft holds its
    /// text, in the order a store reaches them.
    const KEPT_SYNCS: [crate::draft_hold::Step; 6] = [
        crate::draft_hold::PRIMARY_SYNCING,
        crate::draft_hold::MARKER_SYNCING,
        crate::draft_hold::DRAFT_SYNCING,
        crate::draft_hold::DRAFTS_SYNCING,
        crate::draft_hold::STAGING_SYNCING,
        crate::draft_hold::ROOT_SYNCING,
    ];

    const RECOVERED: &str = "# the only copy\n";

    /// The names of what `log` recorded, in order.
    fn steps_of(log: &Mutex<Vec<Reached>>) -> Vec<&'static str> {
        log.lock()
            .unwrap()
            .iter()
            .map(|reached| reached.0)
            .collect()
    }

    /// Fail `step` of `store` once with an injected error; the flag says it
    /// was reached.
    fn fail_at(
        store: &DraftStore,
        step: crate::draft_hold::Step,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        crate::draft_hold::on_step(store.drafts_dir(), step, {
            let failed = failed.clone();
            move |_| {
                failed.store(true, Ordering::SeqCst);
                Err(std::io::Error::other(format!("injected at {step}")))
            }
        });
        failed
    }

    /// Each entry of the directory `dir`, sorted by name, with its bytes and
    /// its modification time, and the directory's own modification time.
    fn snapshot(
        dir: &Path,
    ) -> (
        std::time::SystemTime,
        Vec<(String, Vec<u8>, std::time::SystemTime)>,
    ) {
        let entries = names_in(dir)
            .into_iter()
            .map(|name| {
                let path = dir.join(&name);
                let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
                (name, std::fs::read(&path).unwrap(), modified)
            })
            .collect();
        (std::fs::metadata(dir).unwrap().modified().unwrap(), entries)
    }

    /// The access time of each entry of the directory `dir`, sorted by name,
    /// read by a look that reads no file.
    fn accessed(dir: &Path) -> Vec<std::time::SystemTime> {
        names_in(dir)
            .into_iter()
            .map(|name| {
                std::fs::metadata(dir.join(name))
                    .unwrap()
                    .accessed()
                    .unwrap()
            })
            .collect()
    }

    fn assert_refused(refused: &ChanError, name: &str) {
        assert!(
            matches!(refused, ChanError::PathAlreadyExists(ref taken) if taken == name),
            "{refused:?}"
        );
    }

    /// A keep whose publication succeeded and whose sync after it failed is
    /// unproven; the next keep under the name in the same store makes no
    /// second draft, syncs that draft again and is proven.
    #[test]
    fn a_kept_recovery_whose_sync_failed_is_unproven_and_its_next_keep_proves_the_same_draft() {
        let (_root, store) = workspace_store();
        let failed = fail_at(&store, crate::draft_hold::DRAFTS_SYNCING);

        let first = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();

        assert!(failed.load(Ordering::SeqCst), "the sync never failed");
        let RecoveredDraft::Unproven { id, error } = first else {
            panic!("a keep whose sync failed is not unproven: {first:?}");
        };
        assert!(
            error.to_string().contains("injected at drafts-syncing"),
            "{error:?}"
        );
        let draft = store.drafts_dir().join("recovered-a");
        assert_eq!(
            std::fs::read_to_string(draft.join("draft.md")).unwrap(),
            RECOVERED
        );
        let log = record(&store, &KEPT_SYNCS);

        let second = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();

        assert!(
            matches!(&second, RecoveredDraft::Proven { id: again } if *again == id),
            "{second:?} after {id}"
        );
        assert_eq!(names_in(store.drafts_dir()), ["recovered-a"]);
        assert_eq!(store.draft_id("recovered-a").unwrap(), id);
        assert_eq!(
            steps_of(&log),
            [
                "primary-syncing",
                "marker-syncing",
                "draft-syncing",
                "drafts-syncing",
                "staging-syncing",
                "root-syncing",
            ]
        );
        let log = log.lock().unwrap();
        assert_eq!(log[0].1, draft.join("draft.md"));
        assert_eq!(log[1].1, draft.join(drafts::WORKSPACE_ID_FILE));
        assert_eq!(staged(&store), Vec::<String>::new());
    }

    /// A kept draft whose primary was edited between two keeps, even to text
    /// of the same length, is refused and left as it is, and is not taken on
    /// a later keep either; the next name gets a draft of its own.
    #[test]
    fn a_kept_recovery_whose_draft_was_edited_is_refused_and_the_next_name_gets_a_new_draft() {
        let (_root, store) = workspace_store();
        let first = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        let RecoveredDraft::Proven { id } = first else {
            panic!("{first:?}");
        };
        let draft = store.drafts_dir().join("recovered-a");
        let edited = "# edited by you\n";
        assert_eq!(edited.len(), RECOVERED.len());
        std::fs::write(draft.join("draft.md"), edited).unwrap();
        let before = snapshot(&draft);
        let log = record(&store, &KEPT_SYNCS);

        for keep in ["the first keep after the edit", "a later keep"] {
            let refused = store
                .keep_recovered("recovered-a", "draft.md", RECOVERED)
                .unwrap_err();

            assert_refused(&refused, "recovered-a");
            assert_eq!(snapshot(&draft), before, "{keep} touched the edited draft");
            assert_eq!(steps_of(&log), Vec::<&str>::new(), "{keep} synced");
        }
        let next = store
            .keep_recovered("recovered-a-2", "draft.md", RECOVERED)
            .unwrap();

        let RecoveredDraft::Proven { id: other } = next else {
            panic!("{next:?}");
        };
        assert_ne!(other, id);
        assert_eq!(
            names_in(store.drafts_dir()),
            ["recovered-a", "recovered-a-2"]
        );
        assert_eq!(
            std::fs::read_to_string(store.drafts_dir().join("recovered-a-2/draft.md")).unwrap(),
            RECOVERED
        );
        assert_eq!(
            std::fs::read_to_string(draft.join("draft.md")).unwrap(),
            edited
        );
    }

    /// A draft another store object over the same root published under the
    /// name, holding this very text, is not this store's: the keep is
    /// refused, the draft is left as it is, and nothing is synced.
    #[test]
    fn a_draft_another_store_kept_with_this_text_is_refused_and_left_as_it_is() {
        let root = TempDir::new().unwrap();
        let state = root.path().join("state");
        let earlier = DraftStore::open_workspace(&state).unwrap();
        let kept = earlier
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        assert!(matches!(kept, RecoveredDraft::Proven { .. }), "{kept:?}");
        drop(earlier);
        let store = DraftStore::open_workspace(&state).unwrap();
        let draft = store.drafts_dir().join("recovered-a");
        let before = snapshot(&draft);
        let times = accessed(&draft);
        let log = record(&store, &KEPT_SYNCS);

        let refused = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap_err();

        assert_refused(&refused, "recovered-a");
        assert_eq!(accessed(&draft), times, "the draft found was read");
        assert_eq!(snapshot(&draft), before);
        assert_eq!(steps_of(&log), Vec::<&str>::new());
        assert_eq!(names_in(store.drafts_dir()), ["recovered-a"]);
        assert_eq!(staged(&store), Vec::<String>::new());
    }

    /// A draft `create_draft` made under the name, holding this very text, is
    /// not a kept recovery.
    #[test]
    fn a_draft_create_draft_made_with_this_text_is_not_a_kept_recovery() {
        let (_root, store) = workspace_store();
        store
            .create_draft("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        let draft = store.drafts_dir().join("recovered-a");
        let before = snapshot(&draft);
        let log = record(&store, &KEPT_SYNCS);

        let refused = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap_err();

        assert_refused(&refused, "recovered-a");
        assert_eq!(snapshot(&draft), before);
        assert_eq!(steps_of(&log), Vec::<&str>::new());
    }

    /// A kept draft discarded since is made anew under its name and proven,
    /// its primary and marker synced through the handles they were read back
    /// by before the publication's directories, and the new one is what the
    /// store remembers.
    #[test]
    fn a_kept_recovery_discarded_since_is_made_anew_and_proven() {
        let (_root, store) = workspace_store();
        let first = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        store.discard("recovered-a").unwrap();
        let log = record(&store, &KEPT_SYNCS);

        let anew = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();

        let RecoveredDraft::Proven { id } = &anew else {
            panic!("{anew:?}");
        };
        assert_ne!(id, first.id());
        assert_eq!(
            steps_of(&log),
            [
                "primary-syncing",
                "marker-syncing",
                "draft-syncing",
                "drafts-syncing",
                "staging-syncing",
                "root-syncing"
            ]
        );
        assert_eq!(store.draft_id("recovered-a").unwrap(), *id);
        assert_eq!(
            std::fs::read_to_string(store.drafts_dir().join("recovered-a/draft.md")).unwrap(),
            RECOVERED
        );
        assert_eq!(store.trash_list().unwrap().len(), 1);
        let again = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        assert!(
            matches!(&again, RecoveredDraft::Proven { id: same } if same == id),
            "{again:?}"
        );
    }

    /// A keep that fails while its draft is staged, or at the publication
    /// itself, publishes nothing and remembers nothing, and a retry creates
    /// the draft.
    #[test]
    fn a_kept_recovery_that_fails_before_its_publication_publishes_and_remembers_nothing() {
        use crate::no_replace::hooks::{self, Arm, Point};
        let staging = [
            crate::draft_hold::DIRECTORY_MADE,
            crate::draft_hold::MARKER_WRITTEN,
            crate::draft_hold::PRIMARY_WRITTEN,
        ];
        for case in staging.map(Some).into_iter().chain([None]) {
            let label = case.map_or("the publication", |step| step.name());
            let _arm = hooks::force(Arm::Native);
            let (_root, store) = workspace_store();
            let failed = match case {
                Some(step) => fail_at(&store, step),
                None => {
                    let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    hooks::at(Point::Publish, {
                        let failed = failed.clone();
                        move || {
                            failed.store(true, Ordering::SeqCst);
                            Err(std::io::Error::other("injected at the publication"))
                        }
                    });
                    failed
                }
            };

            let error = store
                .keep_recovered("recovered-a", "draft.md", RECOVERED)
                .unwrap_err();

            assert!(failed.load(Ordering::SeqCst), "{label}: never reached");
            assert!(
                error.to_string().contains("injected at"),
                "{label}: {error:?}"
            );
            assert!(
                !matches!(error, ChanError::PathAlreadyExists(_)),
                "{label}: {error:?}"
            );
            assert!(
                store.list().unwrap().is_empty(),
                "{label}: a draft is listed"
            );
            if store.drafts_dir().exists() {
                assert_eq!(
                    names_in(store.drafts_dir()),
                    Vec::<String>::new(),
                    "{label}"
                );
            }
            assert_eq!(staged(&store), Vec::<String>::new(), "{label}");
            assert!(
                !store.kept.lock().unwrap().contains_key("recovered-a"),
                "{label}: a failed keep is remembered"
            );
            let retried = store
                .keep_recovered("recovered-a", "draft.md", RECOVERED)
                .unwrap();
            assert!(
                matches!(retried, RecoveredDraft::Proven { .. }),
                "{label}: {retried:?}"
            );
        }
    }

    /// Put a new file holding `bytes` at the name `leaf` of the directory
    /// `dir` by a rename, with the modification time of the file it
    /// replaces: another file at the name, of the same length and time where
    /// `bytes` is as long as what it replaces.
    fn replace_in(dir: &Path, leaf: &str, bytes: &[u8]) -> std::io::Result<()> {
        let modified = std::fs::symlink_metadata(dir.join(leaf))?.modified()?;
        let staged = dir.join(format!("{leaf}.replacement"));
        std::fs::write(&staged, bytes)?;
        std::fs::File::options()
            .write(true)
            .open(&staged)?
            .set_modified(modified)?;
        std::fs::rename(&staged, dir.join(leaf))
    }

    /// Arm `step` of `store` once to run `act`; the flag says `act` ran and
    /// returned success.
    fn act_at(
        store: &DraftStore,
        step: crate::draft_hold::Step,
        act: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let acted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        crate::draft_hold::on_step(store.drafts_dir(), step, {
            let acted = acted.clone();
            move |_| {
                act()?;
                acted.store(true, Ordering::SeqCst);
                Ok(())
            }
        });
        acted
    }

    /// A first keep whose sync of `Drafts` failed: the draft `recovered-a`
    /// holds the text, unproven.
    fn kept_unproven(store: &DraftStore) -> RecoveredDraft {
        let failed = fail_at(store, crate::draft_hold::DRAFTS_SYNCING);
        let first = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        assert!(failed.load(Ordering::SeqCst), "the first sync never failed");
        assert!(
            matches!(first, RecoveredDraft::Unproven { .. }),
            "{first:?}"
        );
        first
    }

    fn assert_unproven_as(kept: &RecoveredDraft, id: &str, case: &str) {
        assert!(
            matches!(kept, RecoveredDraft::Unproven { id: same, error }
                if same == id && error.to_string().contains("changed while it was kept")),
            "{case}: {kept:?}"
        );
    }

    /// A kept draft whose primary file is replaced at its name while a keep
    /// syncs it, by other text or by this very text at the same length and
    /// modification time, is not proven: the file synced is not the one the
    /// name holds. The replacement is left as it is. A later keep refuses the
    /// other text, and proves this text in the file that holds it now,
    /// without a second draft.
    #[test]
    fn a_kept_draft_whose_primary_is_replaced_while_it_is_synced_is_not_proven() {
        for replacement in ["# changed\n", RECOVERED] {
            let case = format!("replaced by {replacement:?}");
            let (_root, store) = workspace_store();
            let first = kept_unproven(&store);
            let draft = store.drafts_dir().join("recovered-a");
            let replaced = act_at(&store, crate::draft_hold::PRIMARY_SYNCING, {
                let draft = draft.clone();
                move || replace_in(&draft, "draft.md", replacement.as_bytes())
            });

            let second = store
                .keep_recovered("recovered-a", "draft.md", RECOVERED)
                .unwrap();

            assert!(replaced.load(Ordering::SeqCst), "{case}: never replaced");
            assert_unproven_as(&second, first.id(), &case);
            assert_eq!(
                std::fs::read_to_string(draft.join("draft.md")).unwrap(),
                replacement,
                "{case}"
            );
            let third = store.keep_recovered("recovered-a", "draft.md", RECOVERED);
            if replacement == RECOVERED {
                assert!(
                    matches!(&third, Ok(RecoveredDraft::Proven { id }) if id == first.id()),
                    "{case}: {third:?}"
                );
            } else {
                assert_refused(&third.unwrap_err(), "recovered-a");
            }
            assert_eq!(names_in(store.drafts_dir()), ["recovered-a"], "{case}");
        }
    }

    /// A kept draft whose lifetime marker is replaced at its name, by one
    /// carrying the same ID, while a keep syncs it is not proven; a later
    /// keep proves the marker the name holds now.
    #[test]
    fn a_kept_draft_whose_marker_is_replaced_while_it_is_synced_is_not_proven() {
        let (_root, store) = workspace_store();
        let first = kept_unproven(&store);
        let draft = store.drafts_dir().join("recovered-a");
        let marker = format!("{}\n", first.id());
        let replaced = act_at(&store, crate::draft_hold::MARKER_SYNCING, {
            let draft = draft.clone();
            move || replace_in(&draft, drafts::WORKSPACE_ID_FILE, marker.as_bytes())
        });

        let second = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();

        assert!(replaced.load(Ordering::SeqCst), "never replaced");
        assert_unproven_as(&second, first.id(), "the marker");
        let third = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        assert!(
            matches!(&third, RecoveredDraft::Proven { id } if id == first.id()),
            "{third:?}"
        );
    }

    /// A kept draft whose directory is moved away while a keep syncs it, and
    /// a copy of it, its marker and primary holding the same bytes, put at
    /// its name, is not proven; a later keep proves the copy. Windows refuses
    /// to move a directory a handle holds open, so the move is made on Unix.
    #[cfg(unix)]
    #[test]
    fn a_kept_draft_whose_directory_is_replaced_while_it_is_synced_is_not_proven() {
        let (root, store) = workspace_store();
        let first = kept_unproven(&store);
        let draft = store.drafts_dir().join("recovered-a");
        let aside = root.path().join("aside");
        let marker = format!("{}\n", first.id());
        let replaced = act_at(&store, crate::draft_hold::DRAFT_SYNCING, {
            let draft = draft.clone();
            move || {
                std::fs::rename(&draft, &aside)?;
                std::fs::create_dir(&draft)?;
                std::fs::write(draft.join(drafts::WORKSPACE_ID_FILE), marker)?;
                std::fs::write(draft.join("draft.md"), RECOVERED)
            }
        });

        let second = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();

        assert!(replaced.load(Ordering::SeqCst), "never replaced");
        assert_unproven_as(&second, first.id(), "the directory");
        let third = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();
        assert!(
            matches!(&third, RecoveredDraft::Proven { id } if id == first.id()),
            "{third:?}"
        );
    }

    /// The first keep under a name, whose primary file is replaced at its
    /// name after the publication while the draft's directory is synced, is
    /// not proven, and the replacement is left as it is.
    #[test]
    fn a_first_keep_whose_primary_is_replaced_after_its_publication_is_not_proven() {
        let (_root, store) = workspace_store();
        let draft = store.drafts_dir().join("recovered-a");
        let replaced = act_at(&store, crate::draft_hold::DRAFT_SYNCING, {
            let draft = draft.clone();
            move || replace_in(&draft, "draft.md", b"# changed\n")
        });

        let first = store
            .keep_recovered("recovered-a", "draft.md", RECOVERED)
            .unwrap();

        assert!(replaced.load(Ordering::SeqCst), "never replaced");
        let id = store.draft_id("recovered-a").unwrap();
        assert_unproven_as(&first, &id, "a first keep");
        assert_eq!(
            std::fs::read_to_string(draft.join("draft.md")).unwrap(),
            "# changed\n"
        );
    }

    #[test]
    fn a_workspace_open_sweeps_staging_entries_older_than_an_hour() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("state");
        drop(DraftStore::open_workspace(&root).unwrap());
        let staging = root.canonicalize().unwrap().join(STAGING_DIR_NAME);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let old = staging.join(format!("untitled.{}.1.0", now - 2 * 60 * 60));
        let fresh = staging.join(format!("untitled.{now}.1.1"));
        let foreign = staging.join("notes");
        for dir in [&old, &fresh, &foreign] {
            std::fs::create_dir_all(dir.join("inner")).unwrap();
        }

        let _reopened = DraftStore::open_workspace(&root).unwrap();

        assert!(!old.exists(), "an entry two hours old survived the open");
        assert!(fresh.exists(), "the open swept an entry stamped now");
        assert!(foreign.exists(), "the open swept a name it did not make");
    }

    #[test]
    fn a_standalone_open_sweeps_staging_entries_older_than_an_hour() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("state");
        drop(DraftStore::open(&root).unwrap());
        let staging = root.canonicalize().unwrap().join(STAGING_DIR_NAME);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let old = staging.join(format!("untitled.{}.1.0", now - 2 * 60 * 60));
        let fresh = staging.join(format!("untitled.{now}.1.1"));
        let foreign = staging.join("notes");
        for dir in [&old, &fresh, &foreign] {
            std::fs::create_dir_all(dir.join("inner")).unwrap();
        }

        let _reopened = DraftStore::open(&root).unwrap();

        assert!(!old.exists(), "an entry two hours old survived the open");
        assert!(fresh.exists(), "the open swept an entry stamped now");
        assert!(foreign.exists(), "the open swept a name it did not make");
    }

    /// A standalone store builds a draft under `drafts-staging/`, never
    /// inside `Drafts/`, and a draft directory another writer makes under
    /// the name meanwhile keeps its own files: the create is
    /// `PathAlreadyExists` and leaves nothing staged.
    #[test]
    fn a_standalone_create_stages_beside_drafts_and_keeps_a_late_draft() {
        let (_root, store) = store();
        let staged_in = std::sync::Arc::new(Mutex::new(None));
        let rival = store.drafts_dir().join("untitled");
        crate::draft_hold::on_step(store.drafts_dir(), crate::draft_hold::PRIMARY_WRITTEN, {
            let staged_in = staged_in.clone();
            let rival = rival.clone();
            move |entry| {
                *staged_in.lock().unwrap() = entry.parent().map(Path::to_path_buf);
                std::fs::create_dir_all(&rival)?;
                std::fs::write(rival.join("draft.md"), "# rival\n")
            }
        });

        let refused = store
            .create_draft("untitled", "draft.md", "# staged\n")
            .unwrap_err();

        assert!(
            matches!(refused, ChanError::PathAlreadyExists(ref name) if name == "untitled"),
            "{refused:?}"
        );
        assert_eq!(
            staged_in.lock().unwrap().as_deref(),
            Some(store.staging_dir.as_path())
        );
        assert_eq!(
            std::fs::read_dir(&rival)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["draft.md"]
        );
        assert_eq!(
            std::fs::read_to_string(rival.join("draft.md")).unwrap(),
            "# rival\n"
        );
        assert_eq!(staged(&store), Vec::<String>::new());
        assert_eq!(
            store
                .create_draft("untitled-1", "draft.md", "# staged\n")
                .unwrap(),
            None,
            "a standalone store writes no lifetime marker"
        );
        assert_eq!(
            std::fs::read_dir(store.drafts_dir().join("untitled-1"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["draft.md"]
        );
    }

    #[test]
    fn draft_collision_standalone_is_typed() {
        let (_root, store) = store();
        store.create_draft_dir("occupied").unwrap();
        let error = store.create_draft_dir("occupied").unwrap_err();
        assert!(
            matches!(error, ChanError::PathAlreadyExists(ref path) if path == "occupied"),
            "unexpected collision: {error:?}"
        );
    }

    #[test]
    fn open_creates_and_canonicalizes_the_root_lazily_leaving_subdirs_alone() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("state");
        let store = DraftStore::open(&root).unwrap();
        assert!(root.is_dir(), "store root is created");
        assert!(
            store.drafts_dir().starts_with(root.canonicalize().unwrap()),
            "drafts dir hangs off the canonical root"
        );
        assert!(
            !store.drafts_dir().exists(),
            "Drafts/ does not exist before the first create"
        );
        assert!(store.list().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn open_refuses_a_symlinked_drafts_dir() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("state");
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("Drafts")).unwrap();
        assert!(DraftStore::open(&root).is_err());
    }

    /// A name in the drafts directory held by something that is not a draft
    /// is still taken: the next draft goes under the next name and the entry
    /// is left as it is, though the list shows drafts only.
    #[test]
    fn a_name_held_by_a_file_is_not_offered_for_a_new_draft() {
        let (_t, store) = store();
        std::fs::create_dir_all(store.drafts_dir()).unwrap();
        let file = store.drafts_dir().join("untitled");
        std::fs::write(&file, "not a draft").unwrap();
        assert!(store.list().unwrap().is_empty());

        let name = store.next_untitled_name().unwrap();
        assert_eq!(name, "untitled-1");
        store.create_draft(&name, "draft.md", "# new\n").unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not a draft");
        let listed: Vec<_> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|draft| draft.name)
            .collect();
        assert_eq!(listed, ["untitled-1"]);
    }

    /// On a case-insensitive filesystem a name that differs from an entry's
    /// only by case is taken: the create's own look by that name finds the
    /// entry and refuses it. Name allocation asks the filesystem the same
    /// way, so it offers the next name, not one every create would refuse.
    /// The filesystems here are case-sensitive, so the look is one that
    /// answers as a case-insensitive directory holding `Untitled` would.
    #[test]
    fn a_name_the_filesystem_holds_under_another_spelling_is_not_offered() {
        let (_t, store) = store();
        std::fs::create_dir_all(store.drafts_dir().join("Untitled")).unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let folded = |name: &str| {
            asked.borrow_mut().push(name.to_string());
            name.eq_ignore_ascii_case("Untitled")
        };

        let offered = store.next_untitled_name_by(folded).unwrap();

        assert_eq!(offered, "untitled-1");
        assert_eq!(asked.borrow().first().map(String::as_str), Some("untitled"));
    }

    #[test]
    fn untitled_names_count_up_through_gaps() {
        let (_t, store) = store();
        assert_eq!(store.next_untitled_name().unwrap(), "untitled");
        let created = store.create_draft_dir("untitled").unwrap();
        assert!(
            !created.abs.join(drafts::WORKSPACE_ID_FILE).exists(),
            "standalone Files must keep its visible draft layout"
        );
        assert_eq!(store.next_untitled_name().unwrap(), "untitled-1");
        store.create_draft_dir("untitled-2").unwrap();
        assert_eq!(store.next_untitled_name().unwrap(), "untitled-1");
    }

    #[test]
    fn write_primary_requires_the_draft_dir_and_a_bare_leaf() {
        let (_t, store) = store();
        assert!(
            store
                .write_primary("untitled", "draft.md", "# x\n")
                .is_err(),
            "a write must not resurrect a missing draft dir"
        );
        store.create_draft_dir("untitled").unwrap();
        store
            .write_primary("untitled", "draft.md", "# x\n")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(store.drafts_dir().join("untitled/draft.md")).unwrap(),
            "# x\n"
        );
        assert!(store.write_primary("untitled", "a/b.md", "x").is_err());
        assert!(store.write_primary("untitled", "..", "x").is_err());
    }

    #[test]
    fn discard_lands_flat_labeled_entries_that_restore_in_place() {
        let (_t, store) = store();
        store.create_draft_dir("untitled").unwrap();
        store
            .write_primary("untitled", "draft.md", "# keep\n")
            .unwrap();

        store.discard("untitled").unwrap();

        assert!(!store.drafts_dir().join("untitled").exists());
        let entries = store.trash_list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, "Drafts/untitled");
        assert!(entries[0].is_dir);
        let restored = store.trash_restore(&entries[0].id).unwrap();
        assert_eq!(restored.rel_path, "Drafts/untitled");
        assert_eq!(
            std::fs::read_to_string(store.drafts_dir().join("untitled/draft.md")).unwrap(),
            "# keep\n"
        );
    }

    #[test]
    fn workspace_discard_and_restore_accept_a_missing_identity_marker() {
        let root = TempDir::new().unwrap();
        let store = DraftStore::open_workspace(&root.path().join("state")).unwrap();
        let draft = store.create_draft_dir("broken").unwrap();
        let old_id = store.draft_id("broken").unwrap();
        store
            .write_primary("broken", "draft.md", "# retained\n")
            .unwrap();
        std::fs::remove_file(draft.abs.join(drafts::WORKSPACE_ID_FILE)).unwrap();
        assert!(matches!(
            store.inspect("broken"),
            Err(ChanError::DraftBroken { .. })
        ));

        store.discard("broken").unwrap();
        assert!(!draft.abs.exists());
        let entry = store.trash_list().unwrap().remove(0);
        store.trash_restore(&entry.id).unwrap();
        assert_eq!(
            std::fs::read_to_string(draft.abs.join("draft.md")).unwrap(),
            "# retained\n"
        );
        assert_ne!(store.draft_id("broken").unwrap(), old_id);
    }

    #[test]
    fn workspace_primary_refuses_folded_identity_name() {
        let root = TempDir::new().unwrap();
        let store = DraftStore::open_workspace(&root.path().join("state")).unwrap();
        store.create_draft_dir("a").unwrap();
        assert!(matches!(
            store.write_primary("a", ".CHAN-DRAFT-ID", "replacement"),
            Err(ChanError::ProtectedPath(_))
        ));
    }

    #[test]
    fn trash_restore_refuses_when_a_live_draft_occupies_the_name() {
        let (_t, store) = store();
        store.create_draft_dir("untitled").unwrap();
        store.write_primary("untitled", "draft.md", "v1").unwrap();
        store.discard("untitled").unwrap();
        store.create_draft_dir("untitled").unwrap();
        store.write_primary("untitled", "draft.md", "v2").unwrap();

        let id = store.trash_list().unwrap()[0].id.clone();
        let err = store.trash_restore(&id).unwrap_err();
        assert!(matches!(err, ChanError::TrashOccupied(_)));
        assert_eq!(
            std::fs::read_to_string(store.drafts_dir().join("untitled/draft.md")).unwrap(),
            "v2"
        );
    }

    #[test]
    fn trash_purge_and_empty_delete_permanently() {
        let (_t, store) = store();
        for name in ["a", "b"] {
            store.create_draft_dir(name).unwrap();
            store.write_primary(name, "draft.md", "x").unwrap();
            store.discard(name).unwrap();
        }
        let entries = store.trash_list().unwrap();
        assert_eq!(entries.len(), 2);
        store.trash_purge(&entries[0].id).unwrap();
        assert_eq!(store.trash_list().unwrap().len(), 1);
        assert_eq!(
            store.trash_empty().unwrap(),
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 0
            }
        );
        assert!(store.trash_list().unwrap().is_empty());
    }

    #[test]
    fn trash_empty_keeps_an_entry_marked_for_recovery() {
        let (_t, store) = store();
        store.create_draft_dir("ordinary").unwrap();
        store.write_primary("ordinary", "draft.md", "x").unwrap();
        store.discard("ordinary").unwrap();
        // The meta write fails and the undo is blocked, so the trash entry
        // holds the only copy of the draft and carries the recovery marker.
        store.create_draft_dir("keep").unwrap();
        store
            .write_primary("keep", "draft.md", "the only copy")
            .unwrap();
        trash::inject_test_meta_write_failure(
            &store.trash_dir,
            Some(&store.drafts_dir().join("keep")),
        );
        store.discard("keep").unwrap_err();
        let marked = trash::recovery_marked_ids(&store.trash_dir);
        assert_eq!(marked.len(), 1);
        let payload = store.trash_dir.join(&marked[0]).join("payload");

        let report = store.trash_empty().unwrap();

        assert_eq!(
            report,
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 1
            }
        );
        assert!(store.trash_list().unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(payload.join("draft.md"))
                .ok()
                .as_deref(),
            Some("the only copy"),
            "empty trash destroyed the only remaining copy"
        );

        store.trash_purge(&marked[0]).unwrap();
        assert!(!payload.exists());
        assert!(trash::recovery_marked_ids(&store.trash_dir).is_empty());
    }

    /// A standalone facade over `root`, whose target resolution makes the
    /// promotion targets a store takes.
    fn facade(root: &Path) -> crate::MiniWorkspace {
        crate::MiniWorkspace::open(root, root, 1024 * 1024).unwrap()
    }

    #[test]
    fn promote_moves_a_single_file_draft_to_the_resolved_target() {
        let (tmp, store) = store();
        store.create_draft_dir("untitled").unwrap();
        store
            .write_primary(
                "untitled",
                "untitled.excalidraw",
                "{\"type\":\"excalidraw\"}",
            )
            .unwrap();
        let dest_root = tmp.path().join("dest");
        std::fs::create_dir_all(&dest_root).unwrap();
        let (rel, target) = facade(tmp.path())
            .resolve_write_target("dest/board.excalidraw")
            .unwrap();

        let report = store.promote_to("untitled", &target, &rel).unwrap();

        assert_eq!(report.target_path, "dest/board.excalidraw");
        assert_eq!(report.mode, crate::drafts::DraftPromoteMode::File);
        assert!(!store.drafts_dir().join("untitled").exists());
        assert_eq!(
            std::fs::read_to_string(dest_root.join("board.excalidraw")).unwrap(),
            "{\"type\":\"excalidraw\"}"
        );
    }

    #[test]
    fn promote_refuses_an_occupied_target_and_keeps_the_draft() {
        let (tmp, store) = store();
        store.create_draft_dir("untitled").unwrap();
        store
            .write_primary("untitled", "draft.md", "# x\n")
            .unwrap();
        let dest = tmp.path().join("dest/note.md");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, "existing").unwrap();
        let (rel, target) = facade(tmp.path())
            .resolve_write_target("dest/note.md")
            .unwrap();

        let err = store.promote_to("untitled", &target, &rel).unwrap_err();

        assert!(matches!(err, ChanError::PathAlreadyExists(_)));
        assert!(store.drafts_dir().join("untitled").exists());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "existing");
    }

    #[test]
    fn sweep_reclaims_backdated_entries_on_open() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("state");
        {
            let store = DraftStore::open(&root).unwrap();
            store.create_draft_dir("old").unwrap();
            store.write_primary("old", "draft.md", "x").unwrap();
            store.discard("old").unwrap();
            // Backdate the entry past the retention window.
            let id = store.trash_list().unwrap()[0].id.clone();
            let meta_path = root.join(TRASH_DIR_NAME).join(&id).join("meta.json");
            let raw = std::fs::read_to_string(&meta_path).unwrap();
            let backdated = raw.replace(
                &format!("\"deleted_at\": {}", extract_deleted_at(&raw)),
                &format!(
                    "\"deleted_at\": {}",
                    extract_deleted_at(&raw) - TRASH_RETENTION_SECS - 1
                ),
            );
            std::fs::write(&meta_path, backdated).unwrap();
        }
        let store = DraftStore::open(&root).unwrap();
        assert!(store.trash_list().unwrap().is_empty());
    }

    fn extract_deleted_at(meta_json: &str) -> i64 {
        let value: serde_json::Value = serde_json::from_str(meta_json).unwrap();
        value["deleted_at"].as_i64().unwrap()
    }
}
