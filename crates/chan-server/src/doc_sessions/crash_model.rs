//! A property test of what a crash may leave of one document.
//!
//! A schedule is a seed: from it a small deterministic generator draws a
//! document, one or two attachments and a list of operations (pushes, some
//! of them stale; whole-text writes; flush passes; ticks of the record pass;
//! the record step a close runs; outcomes injected at the store's and the
//! file writer's seams; re-attaches). After every operation, and at the
//! store's and the writer's seams inside one, the test copies the workspace
//! and its editor-session store as they stand, has a fresh registry load the
//! copy, and checks what the load gives against a model of what the pages
//! were answered. A copy has another root and shares no handle and no
//! in-process mark with the registry under test, so it stands for a crash.
//!
//! `CHAN_TEST_CRASH_MODEL_SEED` runs one seed and
//! `CHAN_TEST_CRASH_MODEL_SEEDS` sets how many seeds a run takes. A seed
//! stops at its first failure; every seed runs, and the test fails on any
//! failure, each printed.
#![cfg(unix)]

mod lineage_cuts;

use super::tests::{crashed_copy, drain, fixture, Fixture};
use super::*;
use chan_workspace::fs_ops::durability_hooks::{self, Node, Op as WriterOp};
use chan_workspace::journal_frames::FILE_LIMIT;
use chan_workspace::sidecar_store::stages::{self, Stage};
use changes::Section;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{MutexGuard, PoisonError};

/// How many seeds a run takes unless `CHAN_TEST_CRASH_MODEL_SEEDS` says.
const DEFAULT_SEEDS: u64 = 24;
/// The first seed of a run.
const FIRST_SEED: u64 = 1;
/// How long one operation may take, the copies taken inside it included.
const OP_BOUND: Duration = Duration::from_secs(120);
/// How long a seam waits for the test to take its copy.
const CUT_BOUND: Duration = Duration::from_secs(60);
/// A push's deadline here: long enough that no step of these schedules is
/// abandoned by the clock, so one seed always draws the same answers.
const PUSH_DEADLINE: Duration = Duration::from_secs(30);

/// The operations a schedule draws, with their weights.
const WEIGHTS: [(u64, Kind); 8] = [
    (34, Kind::Push),
    (8, Kind::Write),
    (12, Kind::Flush),
    (6, Kind::Tick),
    (5, Kind::Compact),
    (20, Kind::Store),
    (6, Kind::Writer),
    (6, Kind::Reattach),
];

/// The outcomes a schedule injects at the store, drawn evenly.
const STORE_FAULTS: [StoreFault; 9] = [
    StoreFault::PublishNotDone,
    StoreFault::PublishUnknownLanded,
    StoreFault::PublishUnknownUnlanded,
    StoreFault::CreateNotDone,
    StoreFault::CreateUnknown,
    StoreFault::AppendWriteNotDone,
    StoreFault::AppendSyncUnknown,
    StoreFault::RemoveNotDone,
    StoreFault::RemoveUnknown,
];

/// The answers a schedule injects at the file's writer, drawn evenly.
const WRITER_FAULTS: [WriterFault; 3] = [
    WriterFault::NotPublished,
    WriterFault::UnknownUnpublished,
    WriterFault::UnknownPublished,
];

const WORDS: [&str; 10] = [
    "alpha", "beta", "gamma", "delta", "kilo", "lima", "echo", "zulu", "x", "yy",
];

/// SplitMix64: a deterministic generator whose whole state is one integer.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..n`.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// One item of `table`, drawn by its weight.
    fn weighted<T: Copy>(&mut self, table: &[(u64, T)]) -> T {
        let total = table.iter().map(|(weight, _)| weight).sum();
        let mut at = self.below(total);
        for &(weight, item) in table {
            if at < weight {
                return item;
            }
            at -= weight;
        }
        table[table.len() - 1].1
    }

    fn words(&mut self, count: u64) -> String {
        (0..count)
            .map(|_| WORDS[self.below(WORDS.len() as u64) as usize])
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Push,
    Write,
    Flush,
    Tick,
    Compact,
    Store,
    Writer,
    Reattach,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Write => "write",
            Self::Flush => "flush",
            Self::Tick => "tick",
            Self::Compact => "compact",
            Self::Store => "store",
            Self::Writer => "writer",
            Self::Reattach => "reattach",
        }
    }
}

/// One edit of a text, placed by a fraction of its length so that it applies
/// to whatever text a page holds when it is made.
#[derive(Clone, Debug)]
enum Edit {
    Insert {
        at: u16,
        text: String,
    },
    Delete {
        at: u16,
        len: usize,
    },
    Replace {
        at: u16,
        len: usize,
        text: String,
    },
    /// An update that retains the whole document.
    Retain,
    /// One edit that deletes the whole text and inserts it again with a line
    /// added at `at`: in a large document its frame alone is past the
    /// journal's bound.
    Rewrite {
        at: u16,
        line: String,
    },
}

impl Edit {
    fn drawn(rng: &mut Rng, big: bool) -> Self {
        let at = (rng.next() >> 48) as u16;
        let reach = if big { 4000 } else { 12 };
        let rewrite = if big { 8 } else { 2 };
        match rng.weighted(&[(40, 0), (20, 1), (25, 2), (15, 3), (rewrite, 4)]) {
            0 => Self::Insert {
                at,
                text: insertion(rng, big),
            },
            1 => Self::Delete {
                at,
                len: 1 + rng.below(reach) as usize,
            },
            2 => Self::Replace {
                at,
                len: 1 + rng.below(reach) as usize,
                text: insertion(rng, big),
            },
            3 => Self::Retain,
            _ => Self::Rewrite {
                at,
                line: format!("{}\n", rng.words(3)),
            },
        }
    }

    /// The text `text` becomes, and the change set that makes it.
    fn apply(&self, text: &str) -> (String, ChangeSetJson) {
        let len = text.len();
        let place = |at: u16| (len + 1) * usize::from(at) / 65536;
        let (pos, del, ins) = match self {
            Self::Insert { at, text: ins } => (place(*at), 0, ins.as_str()),
            Self::Delete { at, len: n } => {
                let pos = place(*at);
                (pos, (*n).min(len - pos), "")
            }
            Self::Replace {
                at,
                len: n,
                text: ins,
            } => {
                let pos = place(*at);
                (pos, (*n).min(len - pos), ins.as_str())
            }
            Self::Retain => (0, 0, ""),
            Self::Rewrite { at, line } => {
                let pos = place(*at);
                let next = format!("{}{line}{}", &text[..pos], &text[pos..]);
                let sections = vec![Section::Edit {
                    del: len as u64,
                    lines: next.split('\n').map(String::from).collect(),
                }];
                return (next, ChangeSetJson { sections });
            }
        };
        if del == 0 && ins.is_empty() {
            let sections = if len == 0 {
                Vec::new()
            } else {
                vec![Section::Retain(len as u64)]
            };
            return (text.to_string(), ChangeSetJson { sections });
        }
        let mut sections = Vec::new();
        if pos > 0 {
            sections.push(Section::Retain(pos as u64));
        }
        sections.push(Section::Edit {
            del: del as u64,
            lines: if ins.is_empty() {
                Vec::new()
            } else {
                ins.split('\n').map(String::from).collect()
            },
        });
        let rest = len - pos - del;
        if rest > 0 {
            sections.push(Section::Retain(rest as u64));
        }
        let next = format!("{}{ins}{}", &text[..pos], &text[pos + del..]);
        (next, ChangeSetJson { sections })
    }

    fn describe(&self) -> String {
        let at = |at: &u16| f64::from(*at) / 65536.0;
        match self {
            Self::Insert { at: a, text } => format!("insert {} at {:.3}", brief(text), at(a)),
            Self::Delete { at: a, len } => format!("delete {len} at {:.3}", at(a)),
            Self::Replace { at: a, len, text } => {
                format!("replace {len} at {:.3} with {}", at(a), brief(text))
            }
            Self::Retain => "retain all".to_string(),
            Self::Rewrite { at: a, line } => {
                format!("rewrite all, adding {} at {:.3}", brief(line), at(a))
            }
        }
    }
}

/// An inserted text: a few words, a line end at times, and in a large
/// document at times a block of lines tens of KiB long.
fn insertion(rng: &mut Rng, big: bool) -> String {
    if big && rng.chance(30) {
        let target = 8192 + rng.below(40 * 1024) as usize;
        let mut block = String::with_capacity(target + 80);
        while block.len() < target {
            let _ = writeln!(block, "block {}", rng.words(8));
        }
        return block;
    }
    let count = 1 + rng.below(5);
    let mut text = rng.words(count);
    if rng.chance(40) {
        text.push('\n');
    }
    text
}

/// An outcome injected at the next store operation of its kind on the
/// document's record or journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreFault {
    /// A record's publication fails before anything is written.
    PublishNotDone,
    /// A record's publication renames the record into place and then fails.
    PublishUnknownLanded,
    /// A record's publication call fails, the record not renamed.
    PublishUnknownUnlanded,
    /// A journal's exclusive create fails.
    CreateNotDone,
    /// A journal's creation writes its bytes and then fails its sync.
    CreateUnknown,
    /// An append fails before its write.
    AppendWriteNotDone,
    /// An append writes its bytes and then fails its sync.
    AppendSyncUnknown,
    /// A removal's unlink fails, the file left at its name.
    RemoveNotDone,
    /// A removal unlinks and then fails its directory's sync.
    RemoveUnknown,
}

/// An answer injected at the next write of the document's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriterFault {
    /// The temporary's sync fails: the writer answers that it did not
    /// publish.
    NotPublished,
    /// The publication call fails, nothing renamed: the writer answers that
    /// it does not know.
    UnknownUnpublished,
    /// The folder's sync after the rename fails: the file holds the bytes and
    /// the writer answers that it does not know.
    UnknownPublished,
}

#[derive(Clone, Debug)]
enum Op {
    Push {
        page: usize,
        catch_up: bool,
        edits: Vec<Edit>,
    },
    Write {
        edits: Vec<Edit>,
    },
    Flush,
    Tick,
    Compact,
    Store(StoreFault),
    Writer(WriterFault),
    Reattach {
        page: usize,
    },
}

impl Op {
    fn kind(&self) -> Kind {
        match self {
            Self::Push { .. } => Kind::Push,
            Self::Write { .. } => Kind::Write,
            Self::Flush => Kind::Flush,
            Self::Tick => Kind::Tick,
            Self::Compact => Kind::Compact,
            Self::Store(_) => Kind::Store,
            Self::Writer(_) => Kind::Writer,
            Self::Reattach { .. } => Kind::Reattach,
        }
    }

    fn drawn(rng: &mut Rng, pages: usize, big: bool) -> Self {
        let edits = |rng: &mut Rng| -> Vec<Edit> {
            let count = rng.weighted(&[(60, 1), (25, 2), (15, 3)]);
            (0..count).map(|_| Edit::drawn(rng, big)).collect()
        };
        match rng.weighted(&WEIGHTS) {
            Kind::Push => Self::Push {
                page: rng.below(pages as u64) as usize,
                catch_up: rng.chance(75),
                edits: edits(rng),
            },
            Kind::Write => Self::Write { edits: edits(rng) },
            Kind::Flush => Self::Flush,
            Kind::Tick => Self::Tick,
            Kind::Compact => Self::Compact,
            Kind::Store => Self::Store(STORE_FAULTS[rng.below(STORE_FAULTS.len() as u64) as usize]),
            Kind::Writer => {
                Self::Writer(WRITER_FAULTS[rng.below(WRITER_FAULTS.len() as u64) as usize])
            }
            Kind::Reattach => Self::Reattach {
                page: rng.below(pages as u64) as usize,
            },
        }
    }
}

fn describe_edits(edits: &[Edit]) -> String {
    edits
        .iter()
        .map(Edit::describe)
        .collect::<Vec<_>>()
        .join("; ")
}

/// A seed's document and operations.
struct Schedule {
    seed: u64,
    path: String,
    text: String,
    pages: usize,
    ops: Vec<Op>,
}

fn schedule(seed: u64) -> Schedule {
    let mut rng = Rng(seed);
    let big = rng.chance(12);
    let text = if big {
        let mut text = String::with_capacity(280 * 1024);
        let mut line = 0;
        while text.len() < 270 * 1024 {
            let _ = writeln!(text, "line {line} {}", rng.words(8));
            line += 1;
        }
        text
    } else {
        let mut text = String::new();
        for _ in 0..1 + rng.below(5) {
            let count = 1 + rng.below(6);
            let _ = writeln!(text, "{}", rng.words(count));
        }
        text
    };
    let pages = if rng.chance(60) { 2 } else { 1 };
    let count = if big {
        20 + rng.below(21)
    } else {
        20 + rng.below(41)
    };
    let ops = (0..count)
        .map(|_| Op::drawn(&mut rng, pages, big))
        .collect();
    Schedule {
        seed,
        path: format!("crash-model-{seed}.md"),
        text,
        pages,
        ops,
    }
}

/// A text and the version it is at.
#[derive(Clone, Debug, PartialEq, Eq)]
struct At {
    version: u64,
    text: String,
}

/// What a page could know of the document, and nothing of the server's
/// internals.
#[derive(Clone, Debug)]
struct Model {
    /// The last text and version a `push-ok` or a whole-text write's 200
    /// confirmed.
    confirmed: At,
    /// The text the file holds, as the test made the writer publish it or a
    /// flush frame said.
    file: String,
    /// Steps refused as not recorded, each whole over `confirmed`: the store
    /// may hold any one of them.
    unknown: Vec<At>,
    /// A flush's file write was answered as not known and no flush has been
    /// told written since.
    in_doubt: bool,
    /// The bytes of a flush's intent that the store may still hold
    /// outstanding: the flush in progress, a flush whose file write was
    /// answered as not known, or one in which a store operation failed, until
    /// a flush or a commit with nothing failing ends it. Over a file that
    /// holds those bytes a load keeps the pair as it is: the head at its
    /// version, unwritten.
    intent: Option<String>,
    /// Steps not known were dropped because an answer came only after the
    /// session's repair of its slot was done.
    repaired: bool,
}

/// The state of the model a check belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Row {
    /// The file holds the confirmed text.
    Clean,
    /// The confirmed text is one the file lacks.
    Unwritten,
    /// A step whose outcome is not known may be in the store.
    StepNotKnown,
    /// Such a step was dropped once the session's repair was done.
    Repaired,
    /// A flush's file write is not known to have published, the copy was
    /// taken between a flush's publication call and its settlement, or the
    /// store may hold a flush's intent whose bytes the file and the head
    /// hold.
    FlushInDoubt,
}

/// What an operation in progress may leave at a seam inside it.
#[derive(Clone, Debug, Default)]
struct InFlight {
    /// The whole step a push or a whole-text write in flight would make.
    step: Option<At>,
    /// The text a flush in flight writes.
    flush: Option<String>,
}

/// What a load of a copy may give at one check.
struct Allowed {
    row: Row,
    /// The texts at their versions the load may serve.
    texts: Vec<At>,
    /// What the copy's file may hold.
    files: Vec<String>,
    /// The store holds an outstanding intent whose bytes the file holds: the
    /// load does not adopt the file, so nothing loads clean.
    no_clean: bool,
}

impl Allowed {
    /// Whether `got` is in the allowed set: one of the texts, served clean
    /// where the file holds it and no outstanding intent's bytes are what it
    /// holds, else unwritten at its version; while a flush is in doubt,
    /// unwritten at its version also where the file may hold it.
    fn admits(&self, got: &Got) -> bool {
        self.texts.iter().any(|want| {
            got.text == want.text
                && match got.lifecycle {
                    Lifecycle::Clean => !self.no_clean && self.files.contains(&want.text),
                    Lifecycle::Dirty => {
                        got.version == want.version
                            && (self.row == Row::FlushInDoubt || !self.files.contains(&want.text))
                    }
                    Lifecycle::Conflicted | Lifecycle::Other => false,
                }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    Clean,
    Dirty,
    Conflicted,
    Other,
}

/// What a load of a copy gave.
#[derive(Debug)]
struct Got {
    refused: Option<String>,
    text: String,
    version: u64,
    lifecycle: Lifecycle,
    disk_updates: usize,
    merges: usize,
    set_aside: Vec<String>,
    drafts: Vec<String>,
}

impl Got {
    /// Why `got` is not what `allowed` allows, by the first rule it breaks.
    fn verdict(&self, allowed: &Allowed) -> Option<&'static str> {
        if self.refused.is_some() {
            Some("refused")
        } else if self.lifecycle == Lifecycle::Conflicted {
            Some("conflict")
        } else if self.merges > 0 {
            Some("merge")
        } else if self.disk_updates > 0 {
            Some("disk participant")
        } else if !self.set_aside.is_empty() {
            Some("set aside")
        } else if !self.drafts.is_empty() {
            Some("draft")
        } else if !allowed.admits(self) {
            Some("text")
        } else {
            None
        }
    }
}

/// Where a copy is taken inside an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// The writer's publication call for the document's file, before its
    /// rename.
    FilePublication,
    /// The sync of the file's folder after its rename.
    FileFolderSync,
    /// Before a record's publication writes anything.
    RecordPublication,
    /// A record renamed into place, before its directory is looked at again.
    RecordPublished,
    /// Before a record's unlink.
    RecordRemoval,
    /// Before a journal's unlink.
    JournalRemoval,
    /// A journal's creation wrote its bytes, before their sync.
    JournalCreated,
    /// An append wrote its bytes, before their sync.
    Appended,
}

/// What one of the seams did that the run notes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Fired {
    Store(StoreFault),
    Writer(WriterFault),
    /// A seam waited for its copy past its bound and went on.
    Unreleased(Cut),
}

type CutSender = mpsc::UnboundedSender<(Cut, std::sync::mpsc::Sender<()>)>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The seams of one run: where its document's store operations and file
/// writes stop for a copy, and fail where an outcome is armed.
struct Seams {
    store_root: PathBuf,
    documents: PathBuf,
    record: String,
    journal: String,
    record_leaf: String,
    root: PathBuf,
    root_node: Node,
    leaf: String,
    store_fault: Mutex<Option<StoreFault>>,
    writer_fault: Mutex<Option<WriterFault>>,
    fired: Mutex<Vec<Fired>>,
    /// The last of the document's store files met at its unlink, whose
    /// directory's sync follows.
    unlinked: AtomicBool,
    /// The file's publication call was met in this operation.
    published: AtomicBool,
    /// The file's folder sync after its rename is still to come.
    folder_sync_owed: AtomicBool,
    cuts: CutSender,
}

impl Seams {
    /// Stop here until the test has taken its copy.
    fn cut(&self, cut: Cut) {
        let (release, released) = std::sync::mpsc::channel();
        if self.cuts.send((cut, release)).is_ok()
            && matches!(
                released.recv_timeout(CUT_BOUND),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            )
        {
            lock(&self.fired).push(Fired::Unreleased(cut));
        }
    }

    fn take_store(&self, hit: impl FnOnce(StoreFault) -> bool) -> Option<StoreFault> {
        let mut armed = lock(&self.store_fault);
        let fault = (*armed).filter(|fault| hit(*fault))?;
        *armed = None;
        lock(&self.fired).push(Fired::Store(fault));
        Some(fault)
    }

    /// The answer armed for the next file write, read with the lock let go.
    fn armed_writer(&self) -> Option<WriterFault> {
        *lock(&self.writer_fault)
    }

    fn take_writer(&self, fault: WriterFault) -> bool {
        let mut armed = lock(&self.writer_fault);
        if *armed != Some(fault) {
            return false;
        }
        *armed = None;
        lock(&self.fired).push(Fired::Writer(fault));
        true
    }

    fn at_stage(&self, at: &Path, rel: &str, stage: Stage) -> std::io::Result<()> {
        if at != self.store_root {
            return Ok(());
        }
        let record = rel == self.record;
        let journal = rel == self.journal;
        if !record && !journal && stage != Stage::UnlinkDirSync {
            return Ok(());
        }
        let cut = match stage {
            Stage::PublishStart if record => Some(Cut::RecordPublication),
            Stage::PublishEnd if record => Some(Cut::RecordPublished),
            Stage::Unlink if record => Some(Cut::RecordRemoval),
            Stage::Unlink if journal => Some(Cut::JournalRemoval),
            Stage::FileSync if journal => Some(Cut::JournalCreated),
            Stage::AppendSync if journal => Some(Cut::Appended),
            _ => None,
        };
        if let Some(cut) = cut {
            self.cut(cut);
        }
        let after_unlink =
            stage == Stage::UnlinkDirSync && self.unlinked.swap(false, Ordering::SeqCst);
        let fault = self.take_store(|fault| match fault {
            StoreFault::PublishNotDone => stage == Stage::PublishStart && record,
            StoreFault::PublishUnknownLanded => stage == Stage::PublishEnd && record,
            StoreFault::PublishUnknownUnlanded => false,
            StoreFault::CreateNotDone => stage == Stage::Create && journal,
            StoreFault::CreateUnknown => stage == Stage::FileSync && journal,
            StoreFault::AppendWriteNotDone => stage == Stage::AppendWrite && journal,
            StoreFault::AppendSyncUnknown => stage == Stage::AppendSync && journal,
            StoreFault::RemoveNotDone => stage == Stage::Unlink,
            StoreFault::RemoveUnknown => after_unlink,
        });
        if fault.is_some() {
            return Err(std::io::Error::other("injected store failure"));
        }
        if stage == Stage::Unlink {
            self.unlinked.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn at_write(&self, op: &WriterOp) -> std::io::Result<()> {
        let failed = || Err(std::io::Error::other("injected writer failure"));
        match op {
            WriterOp::Publish { dir, leaf } if *dir == self.root_node && *leaf == *self.leaf => {
                self.cut(Cut::FilePublication);
                self.published.store(true, Ordering::SeqCst);
                if self.take_writer(WriterFault::UnknownUnpublished) {
                    return failed();
                }
                self.folder_sync_owed.store(true, Ordering::SeqCst);
                Ok(())
            }
            WriterOp::SyncDir(node)
                if *node == self.root_node
                    && self.folder_sync_owed.swap(false, Ordering::SeqCst) =>
            {
                self.cut(Cut::FileFolderSync);
                if self.take_writer(WriterFault::UnknownPublished) {
                    return failed();
                }
                Ok(())
            }
            WriterOp::SyncFile(node)
                if self.armed_writer() == Some(WriterFault::NotPublished)
                    && self.is_temporary(node)
                    && self.take_writer(WriterFault::NotPublished) =>
            {
                failed()
            }
            WriterOp::Publish { dir, leaf }
                if *leaf == *self.record_leaf
                    && durability_hooks::node(&self.documents).is_ok_and(|node| node == *dir)
                    && self
                        .take_store(|fault| fault == StoreFault::PublishUnknownUnlanded)
                        .is_some() =>
            {
                failed()
            }
            _ => Ok(()),
        }
    }

    /// Whether `node` is a file in the workspace's root other than the
    /// document: the temporary of the document's write.
    fn is_temporary(&self, node: &Node) -> bool {
        std::fs::read_dir(&self.root).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                *entry.file_name() != *self.leaf
                    && durability_hooks::node(&entry.path()).is_ok_and(|found| found == *node)
            })
        })
    }
}

/// One attachment and what it has been sent.
struct Page {
    handle: Option<DocAttachHandle>,
    frames: mpsc::UnboundedReceiver<String>,
    inbox: Vec<Value>,
    /// How many frames of `inbox` the page has read.
    read: usize,
    /// The version the page holds, from the frames it read.
    known: u64,
}

impl Page {
    fn new(handle: DocAttachHandle, frames: mpsc::UnboundedReceiver<String>) -> Self {
        let mut page = Self {
            handle: Some(handle),
            frames,
            inbox: Vec::new(),
            read: 0,
            known: 0,
        };
        page.collect();
        page.catch_up();
        page
    }

    fn collect(&mut self) {
        self.inbox.extend(drain(&mut self.frames));
    }

    /// Read every frame sent so far.
    fn catch_up(&mut self) {
        for frame in &self.inbox[self.read..] {
            let version = frame["version"].as_u64();
            match frame["type"].as_str() {
                Some("snapshot" | "push-ok") => self.known = version.unwrap_or(self.known),
                Some("updates") => {
                    let count = frame["updates"].as_array().map_or(0, Vec::len) as u64;
                    self.known = version.unwrap_or(self.known) + count;
                }
                _ => {}
            }
        }
        self.read = self.inbox.len();
    }
}

/// A failure of one check.
struct Failure {
    seed: u64,
    op: usize,
    at: String,
    row: Row,
    kind: &'static str,
    got: String,
    report: String,
}

/// What a seed's run found.
struct Outcome {
    failures: Vec<Failure>,
    copies: usize,
    tally: Tally,
    /// The length of the seed's document.
    bytes: usize,
    ops: usize,
    took: Duration,
}

/// What a run met, counted for its summary.
#[derive(Default)]
struct Tally {
    /// The copies checked, by the operation and the place each was taken
    /// and the row it was checked in.
    checked: BTreeMap<(String, Row), usize>,
    /// The answers, by the operation and the answer with its numbers cut.
    answers: BTreeMap<String, usize>,
    /// The longest the document's journal was after an operation.
    journal_max: u64,
}

impl Tally {
    fn add(&mut self, other: Tally) {
        for (key, count) in other.checked {
            *self.checked.entry(key).or_default() += count;
        }
        for (key, count) in other.answers {
            *self.answers.entry(key).or_default() += count;
        }
        self.journal_max = self.journal_max.max(other.journal_max);
    }

    fn print(&self) {
        let mut places: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for ((place, row), count) in &self.checked {
            places
                .entry(place.as_str())
                .or_default()
                .push(format!("{row:?} {count}"));
        }
        for (place, rows) in places {
            println!("crash model: copies at {place}: {}", rows.join(", "));
        }
        for (answer, count) in &self.answers {
            println!("crash model: answered {answer}: {count}");
        }
        println!(
            "crash model: the longest journal after an operation: {} bytes",
            self.journal_max
        );
    }
}

/// `answer` with every run of digits cut to `N`, so that answers count by
/// their kind.
fn without_numbers(answer: &str) -> String {
    let mut out = String::with_capacity(answer.len());
    let mut digits = false;
    for c in answer.chars() {
        if c.is_ascii_digit() {
            if !digits {
                out.push('N');
            }
            digits = true;
        } else {
            out.push(c);
            digits = false;
        }
    }
    out
}

/// The text `text` stands for in a report: short texts whole, long ones by
/// their size and ends.
fn brief(text: &str) -> String {
    if text.len() <= 48 {
        return format!("{text:?}");
    }
    let head: String = text.chars().take(16).collect();
    let tail: String = {
        let rev: Vec<char> = text.chars().rev().take(16).collect();
        rev.into_iter().rev().collect()
    };
    format!("{} bytes {head:?}..{tail:?}", text.len())
}

/// The files under `dir`, by their path below it; none where it is absent.
fn files_under(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path.display().to_string());
        }
    }
    found
}

/// A load of `path` over `copy` by its own registry: what it serves, the
/// merges it made, what it set aside and the drafts it made.
async fn load(copy: &Fixture, path: &str) -> Got {
    let merges = load_merges::watch(path);
    let attached = copy
        .registry
        .attach(&copy.workspace, path, "w-copy", None)
        .await;
    let mut got = Got {
        refused: None,
        text: String::new(),
        version: 0,
        lifecycle: Lifecycle::Other,
        disk_updates: 0,
        merges: merges.try_iter().count(),
        set_aside: files_under(&copy.workspace.paths().editor_sessions.join("unusable")),
        drafts: files_under(copy.workspace.drafts_dir()),
    };
    match attached {
        Ok(handle) => {
            let st = handle.session().lock_state();
            got.text.clone_from(&st.text);
            got.version = st.image.version;
            got.lifecycle = match st.session_state {
                SessionState::Clean => Lifecycle::Clean,
                SessionState::Dirty { .. } => Lifecycle::Dirty,
                SessionState::Conflicted(_) => Lifecycle::Conflicted,
                _ => Lifecycle::Other,
            };
            got.disk_updates = st
                .tail
                .entries
                .iter()
                .filter(|update| update.client_id == DISK_CLIENT)
                .count();
        }
        Err(error) => got.refused = Some(error.to_string()),
    }
    got
}

/// A flush an operation ran, for the model to read once its seams are known.
struct Flushed {
    text: String,
    told: bool,
    before: Option<String>,
}

/// One seed's run: its fixture, its seams, its pages and its model.
struct Run {
    plan: Schedule,
    fx: Arc<Fixture>,
    session: Arc<DocSession>,
    seams: Arc<Seams>,
    cuts: Option<mpsc::UnboundedReceiver<(Cut, std::sync::mpsc::Sender<()>)>>,
    _observing: (stages::Observing, durability_hooks::ObserverGuard),
    pages: Vec<Page>,
    /// How many frames of the first page's inbox the model has read for
    /// flush frames.
    flush_seen: usize,
    model: Model,
    /// Every confirmed text by its version.
    history: BTreeMap<u64, String>,
    log: Vec<String>,
    current: String,
    failures: Vec<Failure>,
    copies: usize,
    /// The kind of the operation in progress.
    kind: &'static str,
    /// The flush the operation in progress ran: its text, whether it was
    /// told anything, and the intent the model held before it.
    flushed: Option<Flushed>,
    tally: Tally,
}

impl Run {
    async fn new(seed: u64) -> Self {
        let plan = schedule(seed);
        let fx = Arc::new(fixture(&[(plan.path.as_str(), plan.text.as_str())]));
        fx.registry.test_set_push_deadline(PUSH_DEADLINE);
        let mut pages = Vec::new();
        for ix in 0..plan.pages {
            let mut handle = fx
                .registry
                .attach(&fx.workspace, &plan.path, &format!("w{ix}"), None)
                .await
                .expect("the first attaches");
            let frames = handle.take_frames();
            pages.push(Page::new(handle, frames));
        }
        let session = Arc::clone(
            pages[0]
                .handle
                .as_ref()
                .expect("an attached page")
                .session(),
        );
        let store_root = fx
            .workspace
            .editor_sessions()
            .expect("the record store")
            .root()
            .to_path_buf();
        let (cuts_tx, cuts) = mpsc::unbounded_channel();
        let seams = Arc::new(Seams {
            documents: store_root.join("v1/documents"),
            store_root,
            record: format!("v1/documents/{}.json", plan.path),
            journal: format!("v1/documents/{}.journal", plan.path),
            record_leaf: format!("{}.json", plan.path),
            root: fx.root.path().to_path_buf(),
            root_node: durability_hooks::node(fx.root.path()).expect("the root's node"),
            leaf: plan.path.clone(),
            store_fault: Mutex::new(None),
            writer_fault: Mutex::new(None),
            fired: Mutex::new(Vec::new()),
            unlinked: AtomicBool::new(false),
            published: AtomicBool::new(false),
            folder_sync_owed: AtomicBool::new(false),
            cuts: cuts_tx,
        });
        let at_stage = Arc::clone(&seams);
        let at_write = Arc::clone(&seams);
        let observing = (
            stages::observe(move |at, rel, stage| at_stage.at_stage(at, rel, stage)),
            durability_hooks::observe(move |op| at_write.at_write(op)),
        );
        let initial = At {
            version: 0,
            text: plan.text.clone(),
        };
        Self {
            fx,
            session,
            seams,
            cuts: Some(cuts),
            _observing: observing,
            pages,
            flush_seen: 0,
            model: Model {
                file: plan.text.clone(),
                confirmed: initial,
                unknown: Vec::new(),
                in_doubt: false,
                intent: None,
                repaired: false,
            },
            history: BTreeMap::from([(0, plan.text.clone())]),
            plan,
            log: Vec::new(),
            current: String::new(),
            failures: Vec::new(),
            copies: 0,
            kind: "start",
            flushed: None,
            tally: Tally::default(),
        }
    }

    /// Whether the run stops: a check failed.
    fn stopped(&self) -> bool {
        !self.failures.is_empty()
    }

    async fn run(mut self) -> Outcome {
        let started = Instant::now();
        let ops = self.plan.ops.clone();
        let mut ix = 0;
        for op in &ops {
            self.step(ix, op).await;
            ix += 1;
            if self.stopped() {
                break;
            }
        }
        if !self.stopped() {
            self.quiesce(ix).await;
        }
        Outcome {
            failures: self.failures,
            copies: self.copies,
            tally: self.tally,
            bytes: self.plan.text.len(),
            ops: ix,
            took: started.elapsed(),
        }
    }

    async fn step(&mut self, ix: usize, op: &Op) {
        self.kind = op.kind().name();
        match op {
            Op::Push {
                page,
                catch_up,
                edits,
            } => self.push(ix, *page, *catch_up, edits).await,
            Op::Write { edits } => self.write(ix, edits).await,
            Op::Flush => self.flush(ix, "flush pass").await,
            Op::Tick => {
                self.current = "tick of the record pass".to_string();
                let (session, fx) = (Arc::clone(&self.session), Arc::clone(&self.fx));
                let task = tokio::spawn(async move {
                    session.persist_pending_recovery(&fx.workspace).await;
                });
                self.serve(ix, &InFlight::default(), task).await;
                self.note(ix, "done");
            }
            Op::Compact => {
                self.current = "record step of the committed state".to_string();
                let (session, fx) = (Arc::clone(&self.session), Arc::clone(&self.fx));
                let task = tokio::spawn(async move {
                    session.persist_recovery(&fx.workspace).await;
                });
                self.serve(ix, &InFlight::default(), task).await;
                self.note(ix, "done");
            }
            Op::Store(fault) => {
                self.current = format!("arm the next store operation: {fault:?}");
                *lock(&self.seams.store_fault) = Some(*fault);
                self.note(ix, "armed");
            }
            Op::Writer(fault) => {
                self.current = format!("arm the next file write: {fault:?}");
                *lock(&self.seams.writer_fault) = Some(*fault);
                self.note(ix, "armed");
            }
            Op::Reattach { page } => {
                self.current = format!("detach and attach page {page}");
                self.reattach(ix, *page).await;
                let known = self.pages[*page].known;
                self.note(ix, &format!("snapshot v{known}"));
            }
        }
        self.after(ix).await;
    }

    fn note(&mut self, ix: usize, answer: &str) {
        *self
            .tally
            .answers
            .entry(format!("{} -> {}", self.kind, without_numbers(answer)))
            .or_default() += 1;
        let line = format!("#{ix} {} -> {answer}", self.current);
        self.log.push(line);
    }

    /// Run `task`, an operation, to its end, taking a copy and checking it
    /// at each seam it stops at.
    async fn serve<T: Send + 'static>(
        &mut self,
        ix: usize,
        during: &InFlight,
        mut task: tokio::task::JoinHandle<T>,
    ) -> T {
        let mut cuts = self.cuts.take().expect("the cut receiver");
        self.seams.published.store(false, Ordering::SeqCst);
        let bound = tokio::time::sleep(OP_BOUND);
        tokio::pin!(bound);
        let ended = loop {
            tokio::select! {
                ended = &mut task => break ended,
                Some((cut, release)) = cuts.recv() => {
                    self.check_copy(ix, &format!("{cut:?}"), Some(cut), during).await;
                    let _ = release.send(());
                }
                () = &mut bound => panic!(
                    "seed {}: operation {ix} ({}) did not end within {OP_BOUND:?}\n{}",
                    self.plan.seed,
                    self.current,
                    self.log.join("\n")
                ),
            }
        };
        self.cuts = Some(cuts);
        ended.unwrap_or_else(|error| {
            panic!(
                "seed {}: operation {ix} ({}) failed: {error}",
                self.plan.seed, self.current
            )
        })
    }

    async fn push(&mut self, ix: usize, page_ix: usize, catch_up: bool, edits: &[Edit]) {
        let (base, handle, mark) = {
            let page = &mut self.pages[page_ix];
            page.collect();
            if catch_up {
                page.catch_up();
            }
            let handle = page.handle.take().expect("an attached page");
            (page.known, handle, page.inbox.len())
        };
        let Some(from) = self.history.get(&base).cloned() else {
            panic!(
                "seed {}: page {page_ix} holds v{base}, which no answer confirmed",
                self.plan.seed
            );
        };
        self.current = format!(
            "push from page {page_ix}{} at v{base}: {}",
            if catch_up { "" } else { " (not caught up)" },
            describe_edits(edits)
        );
        let mut text = from;
        let mut texts = Vec::new();
        let mut updates = Vec::new();
        for edit in edits {
            let (next, changes) = edit.apply(&text);
            updates.push(UpdateJson {
                client_id: format!("c{page_ix}"),
                changes,
            });
            texts.push(next.clone());
            text = next;
        }
        let next = base + updates.len() as u64;
        let journal_before = std::fs::metadata(self.seams.store_root.join(&self.seams.journal))
            .map_or(0, |meta| meta.len());
        let inserted: usize = edits
            .iter()
            .map(|edit| match edit {
                Edit::Insert { text, .. } | Edit::Replace { text, .. } => text.len(),
                Edit::Rewrite { .. } => text.len(),
                Edit::Delete { .. } | Edit::Retain => 0,
            })
            .sum();
        if journal_before as usize + inserted > FILE_LIMIT {
            *self
                .tally
                .answers
                .entry("push -> (its text carries the journal past its bound)".to_string())
                .or_default() += 1;
        }
        let during = InFlight {
            step: (base == self.model.confirmed.version).then(|| At {
                version: next,
                text: text.clone(),
            }),
            flush: None,
        };
        let workspace = Arc::clone(&self.fx.workspace);
        let task = tokio::spawn(async move {
            let pushed = handle.push(Ok(&workspace), base, None, updates).await;
            (handle, pushed)
        });
        let (handle, pushed) = self.serve(ix, &during, task).await;
        let seed = self.plan.seed;
        let answer = {
            let page = &mut self.pages[page_ix];
            page.handle = Some(handle);
            page.collect();
            match pushed {
                Ok(_) => page.inbox[mark..]
                    .iter()
                    .rev()
                    .find_map(|frame| match frame["type"].as_str() {
                        Some("push-ok") => Some(Ok(frame["version"].as_u64().unwrap_or(0))),
                        Some("push-stale") => Some(Err("push-stale".to_string())),
                        _ => None,
                    })
                    .unwrap_or_else(|| {
                        panic!("seed {seed}: a push answered Ok with no answer frame")
                    }),
                Err(error) => Err(format!("{error:?}")),
            }
        };
        match answer {
            Ok(version) => {
                self.note(ix, &format!("push-ok v{version}"));
                for (k, made) in texts.into_iter().enumerate() {
                    self.history.insert(base + 1 + k as u64, made);
                }
                self.model.confirmed = At { version, text };
                self.model.unknown.clear();
                self.model.repaired = false;
                self.end_intent();
                let page = &mut self.pages[page_ix];
                page.read = page.inbox.len();
                page.known = version;
            }
            Err(stale) if stale == "push-stale" => {
                self.note(ix, "push-stale");
                if !self.model.unknown.is_empty() {
                    self.model.unknown.clear();
                    self.model.repaired = true;
                }
            }
            Err(refused) => {
                self.note(ix, &refused);
                if refused == "NotRecorded" {
                    if let Some(step) = during.step {
                        self.model.unknown.push(step);
                        self.model.repaired = false;
                    }
                }
                self.reattach(ix, page_ix).await;
            }
        }
    }

    async fn write(&mut self, ix: usize, edits: &[Edit]) {
        let from = self.model.confirmed.clone();
        let mut text = from.text.clone();
        for edit in edits {
            text = edit.apply(&text).0;
        }
        self.current = format!(
            "whole-text write at v{}: {}",
            from.version,
            describe_edits(edits)
        );
        // A page's write names the version and the object it read and the
        // hash of the text it read: with no file token, the base hash is what
        // admits it over a session that holds a file time.
        let view = self.session.http_write_view();
        let preconditions = WritePreconditions {
            authority_version: Some(view.authority_version),
            authority_epoch: view.epoch,
            base_sha256: Some(chan_workspace::loaded_text_sha256(&from.text)),
            arrived: Some(Instant::now()),
            ..WritePreconditions::default()
        };
        let step = At {
            version: from.version + 1,
            text: text.clone(),
        };
        let during = InFlight {
            step: (text != from.text).then(|| step.clone()),
            flush: None,
        };
        let (session, fx, sent) = (
            Arc::clone(&self.session),
            Arc::clone(&self.fx),
            text.clone(),
        );
        let task = tokio::spawn(async move {
            session
                .apply_http_replace(
                    &fx.workspace,
                    "$http",
                    &sent,
                    preconditions,
                    fx.registry.freezes(),
                    fx.registry.write_deadline_length(),
                )
                .await
        });
        match self.serve(ix, &during, task).await {
            Ok(HttpReplaceOutcome::Applied { version }) if version > from.version => {
                self.note(ix, &format!("applied v{version}"));
                self.history.insert(version, text.clone());
                self.model.confirmed = At { version, text };
                self.model.unknown.clear();
                self.model.repaired = false;
                self.end_intent();
            }
            Ok(outcome) => {
                let answer = match outcome {
                    HttpReplaceOutcome::Applied { version } => format!("applied at v{version}"),
                    HttpReplaceOutcome::Stale { .. } => "stale".to_string(),
                    HttpReplaceOutcome::Conflicted { .. } => "conflicted".to_string(),
                    HttpReplaceOutcome::PreconditionRequired { .. } => {
                        "precondition required".to_string()
                    }
                    HttpReplaceOutcome::FileAtPath { .. } => "file at path".to_string(),
                    HttpReplaceOutcome::Frozen => "frozen".to_string(),
                    HttpReplaceOutcome::Closed => "closed".to_string(),
                    HttpReplaceOutcome::Removed => "removed".to_string(),
                };
                self.note(ix, &answer);
            }
            Err(HttpWriteError::Unrecorded { .. }) => {
                self.note(ix, "unrecorded");
                if let Some(step) = during.step {
                    self.model.unknown.push(step);
                    self.model.repaired = false;
                }
            }
            Err(error) => self.note(ix, &format!("{error:?}")),
        }
    }

    async fn flush(&mut self, ix: usize, label: &str) {
        self.current = label.to_string();
        self.session.lock_state().flush_now = true;
        let before = self.model.intent.clone();
        let text = self.model.confirmed.text.clone();
        // An intent outstanding from a write not known to have published is
        // the one the store holds: no new capture replaces it.
        if !self.model.in_doubt {
            self.model.intent = Some(text.clone());
        }
        let fx = Arc::clone(&self.fx);
        let task = tokio::spawn(path_gate::top_level(async move {
            fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        }));
        let during = InFlight {
            step: None,
            flush: Some(self.model.confirmed.text.clone()),
        };
        self.serve(ix, &during, task).await;
        let told: Vec<String> = {
            let page = &mut self.pages[0];
            page.collect();
            page.inbox[self.flush_seen..]
                .iter()
                .filter(|frame| frame["type"] == "flush")
                .map(|frame| match frame["error"].as_str() {
                    Some(error) => format!("flush error {error:?}"),
                    None => format!("flush dirty={}", frame["dirty"]),
                })
                .collect()
        };
        self.flushed = Some(Flushed {
            text,
            told: !told.is_empty(),
            before,
        });
        let answer = if told.is_empty() {
            "no flush frame".to_string()
        } else {
            told.join(", ")
        };
        self.note(ix, &answer);
    }

    /// A commit or a flush with nothing failing leaves no flush's intent in
    /// the store, but one outstanding from a write not known to have
    /// published, which every record written since carries.
    fn end_intent(&mut self) {
        if !self.model.in_doubt {
            self.model.intent = None;
        }
    }

    async fn reattach(&mut self, ix: usize, page_ix: usize) {
        drop(self.pages[page_ix].handle.take());
        let (fx, path) = (Arc::clone(&self.fx), self.plan.path.clone());
        let task = tokio::spawn(async move {
            let attached = fx
                .registry
                .attach(&fx.workspace, &path, &format!("w{page_ix}"), None)
                .await;
            attached.map(|mut handle| {
                let frames = handle.take_frames();
                (handle, frames)
            })
        });
        let (handle, frames) = self
            .serve(ix, &InFlight::default(), task)
            .await
            .unwrap_or_else(|error| {
                panic!("seed {}: a re-attach was refused: {error}", self.plan.seed)
            });
        self.pages[page_ix] = Page::new(handle, frames);
        if page_ix == 0 {
            self.flush_seen = 0;
        }
    }

    /// What every operation ends with: the frames and seams read into the
    /// model, then the live session and a copy checked.
    async fn after(&mut self, ix: usize) {
        for page in &mut self.pages {
            page.collect();
        }
        let fired = std::mem::take(&mut *lock(&self.seams.fired));
        // A flush told written settles a write not known to have published.
        // One that leaves the session dirty is the pass publishing again what
        // the file held (the intent's bytes, or what it was captured over);
        // one that leaves it clean published the confirmed text.
        let (mut settled, mut written) = (false, false);
        for frame in &self.pages[0].inbox[self.flush_seen..] {
            if frame["type"] == "flush" && frame["error"].is_null() {
                settled = true;
                written |= frame["dirty"] == false;
            }
        }
        self.flush_seen = self.pages[0].inbox.len();
        if settled {
            self.model.in_doubt = false;
        }
        if written {
            self.model.file.clone_from(&self.model.confirmed.text);
            self.model.unknown.clear();
            self.model.repaired = false;
        }
        for fired in &fired {
            match fired {
                Fired::Writer(WriterFault::UnknownPublished) => {
                    self.model.file.clone_from(&self.model.confirmed.text);
                    self.model.in_doubt = true;
                }
                Fired::Writer(WriterFault::UnknownUnpublished) => self.model.in_doubt = true,
                _ => {}
            }
        }
        if let Some(flushed) = self.flushed.take() {
            let store_failed = fired.iter().any(|fired| matches!(fired, Fired::Store(_)));
            // The intent of a write not known to have published stays as the
            // flush set it. Otherwise a store operation that failed may have
            // left an intent, or a settlement, not done: the store may still
            // hold the intent this flush wrote, or the one before it.
            if !self.model.in_doubt {
                self.model.intent = match (store_failed, flushed.told) {
                    (true, true) => Some(flushed.text),
                    (true, false) => flushed.before,
                    (false, _) => None,
                };
            }
        }
        if !fired.is_empty() {
            if let Some(line) = self.log.last_mut() {
                let _ = write!(line, " [fired: {fired:?}]");
            }
        }
        if let Ok(meta) = std::fs::metadata(self.seams.store_root.join(&self.seams.journal)) {
            self.tally.journal_max = self.tally.journal_max.max(meta.len());
        }
        self.check_live(ix);
        self.check_copy(ix, "after", None, &InFlight::default())
            .await;
    }

    /// Flush passes with nothing armed until the file holds the confirmed
    /// text and the session is clean, then the check that it does.
    async fn quiesce(&mut self, mut ix: usize) {
        self.kind = "quiesce";
        *lock(&self.seams.store_fault) = None;
        *lock(&self.seams.writer_fault) = None;
        for _ in 0..3 {
            if self.on_disk().0 {
                break;
            }
            self.flush(ix, "quiesce: flush pass").await;
            self.after(ix).await;
            ix += 1;
            if self.stopped() {
                return;
            }
        }
        let (settled, got) = self.on_disk();
        if !settled {
            self.current = "quiesce".to_string();
            let row = self.allowed(&InFlight::default(), None).row;
            self.fail(ix, "quiesce", row, "no capture", got);
        }
    }

    /// Whether the live session is clean and its file holds the confirmed
    /// text, and what they hold.
    fn on_disk(&self) -> (bool, String) {
        let disk =
            std::fs::read_to_string(self.fx.root.path().join(&self.plan.path)).unwrap_or_default();
        let st = self.session.lock_state();
        let clean = matches!(st.session_state, SessionState::Clean);
        (
            clean && disk == self.model.confirmed.text && st.text == disk,
            format!(
                "live session clean={clean} at v{}, the file holds {}",
                st.image.version,
                self.name(&disk)
            ),
        )
    }

    /// The live session holds the confirmed text and no update of the disk
    /// participant.
    fn check_live(&mut self, ix: usize) {
        let (text, version, disk_updates) = {
            let st = self.session.lock_state();
            (
                st.text.clone(),
                st.image.version,
                st.tail
                    .entries
                    .iter()
                    .filter(|update| update.client_id == DISK_CLIENT)
                    .count(),
            )
        };
        let row = self.allowed(&InFlight::default(), None).row;
        let got = format!(
            "the live session holds {} at v{version}, {disk_updates} disk updates",
            self.name(&text)
        );
        if text != self.model.confirmed.text || version != self.model.confirmed.version {
            self.fail(ix, "live", row, "live text", got);
        } else if disk_updates > 0 {
            self.fail(ix, "live", row, "disk participant", got);
        }
    }

    /// The allowed set at a check, with an operation in flight, at the seam
    /// `cut` inside it or after it.
    fn allowed(&self, during: &InFlight, cut: Option<Cut>) -> Allowed {
        let model = &self.model;
        let published = during.flush.is_some() && self.seams.published.load(Ordering::SeqCst);
        // The store may hold an outstanding intent whose bytes the file and
        // the head both hold: a load keeps the pair, the head unwritten.
        let target_held = model
            .intent
            .as_ref()
            .is_some_and(|bytes| *bytes == model.file && *bytes == model.confirmed.text);
        // Past a flush's publication and before its settlement, and while a
        // write not known to have published left its bytes in the file, the
        // pair carries the intent those bytes are the target of.
        // A flush pass may publish those bytes again, settle, and then
        // capture and publish the head: inside one, the doubt decides
        // nothing.
        let no_clean = cut == Some(Cut::FileFolderSync)
            || (model.in_doubt
                && during.flush.is_none()
                && model.intent.as_ref() == Some(&model.file));
        let row = if model.in_doubt || published || target_held {
            Row::FlushInDoubt
        } else if !model.unknown.is_empty() || during.step.is_some() {
            Row::StepNotKnown
        } else if model.repaired {
            Row::Repaired
        } else if model.file == model.confirmed.text {
            Row::Clean
        } else {
            Row::Unwritten
        };
        let mut texts = vec![model.confirmed.clone()];
        texts.extend(model.unknown.iter().cloned());
        texts.extend(during.step.iter().cloned());
        let mut files = vec![model.file.clone()];
        if published {
            files.extend(during.flush.iter().cloned());
        }
        Allowed {
            row,
            texts,
            files,
            no_clean,
        }
    }

    /// Copy the workspace and its store as they stand, load the copy by a
    /// fresh registry and check what it gives.
    async fn check_copy(&mut self, ix: usize, at: &str, cut: Option<Cut>, during: &InFlight) {
        let allowed = self.allowed(during, cut);
        let copy = crashed_copy(&self.fx);
        let got = load(&copy, &self.plan.path).await;
        drop(copy);
        self.copies += 1;
        *self
            .tally
            .checked
            .entry((format!("{}/{at}", self.kind), allowed.row))
            .or_default() += 1;
        if let Some(kind) = got.verdict(&allowed) {
            let described = self.describe_got(&got);
            let mut model = self.describe_allowed(&allowed);
            if let Some(step) = &during.step {
                let _ = write!(
                    model,
                    "; in flight: v{} {}",
                    step.version,
                    self.name(&step.text)
                );
            }
            self.fail(ix, at, allowed.row, kind, format!("{described}\n  {model}"));
        }
    }

    fn fail(&mut self, ix: usize, at: &str, row: Row, kind: &'static str, got: String) {
        let mut report = String::new();
        let _ = writeln!(
            report,
            "crash model: seed {} failed at operation {ix} ({at}): {kind}, row {row:?}",
            self.plan.seed
        );
        let _ = writeln!(
            report,
            "  document {} of {} bytes, {} page(s); rerun with CHAN_TEST_CRASH_MODEL_SEED={}",
            self.plan.path,
            self.plan.text.len(),
            self.plan.pages,
            self.plan.seed
        );
        let _ = writeln!(report, "  operations so far:");
        for line in &self.log {
            let _ = writeln!(report, "    {line}");
        }
        if self.log.len() <= ix {
            let _ = writeln!(report, "    #{ix} {} (in progress)", self.current);
        }
        let _ = writeln!(report, "  model: {}", self.describe_model());
        let _ = writeln!(report, "  the load gave: {got}");
        self.failures.push(Failure {
            seed: self.plan.seed,
            op: ix,
            at: at.to_string(),
            row,
            kind,
            got,
            report,
        });
    }

    /// `text` named by the confirmed version that holds it, else in brief.
    fn name(&self, text: &str) -> String {
        match self.history.iter().rev().find(|(_, held)| *held == text) {
            Some((version, _)) => format!("v{version}'s text"),
            None => format!("a text no answer confirmed ({})", brief(text)),
        }
    }

    fn describe_model(&self) -> String {
        let model = &self.model;
        let unknown: Vec<String> = model
            .unknown
            .iter()
            .map(|step| format!("v{} {}", step.version, brief(&step.text)))
            .collect();
        let intent = model
            .intent
            .as_ref()
            .map_or_else(|| "none".to_string(), |bytes| self.name(bytes));
        format!(
            "confirmed v{} ({}); the file holds {}; steps not known {unknown:?}; flush in doubt \
             {}; an intent the store may hold: {intent}; repaired {}",
            model.confirmed.version,
            brief(&model.confirmed.text),
            self.name(&model.file),
            model.in_doubt,
            model.repaired
        )
    }

    fn describe_allowed(&self, allowed: &Allowed) -> String {
        let texts: Vec<String> = allowed
            .texts
            .iter()
            .map(|want| format!("v{} {}", want.version, brief(&want.text)))
            .collect();
        let files: Vec<String> = allowed.files.iter().map(|file| self.name(file)).collect();
        format!(
            "allowed: {texts:?} over a file holding one of {files:?}{}",
            if allowed.no_clean { ", none clean" } else { "" }
        )
    }

    fn describe_got(&self, got: &Got) -> String {
        if let Some(refused) = &got.refused {
            return format!("refused: {refused}");
        }
        format!(
            "{} at v{} ({}), {:?}, {} merges, {} disk updates, set aside {:?}, drafts {:?}",
            self.name(&got.text),
            got.version,
            brief(&got.text),
            got.lifecycle,
            got.merges,
            got.disk_updates,
            got.set_aside,
            got.drafts
        )
    }
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

/// For every schedule the generator makes, at every step of it, a copy of
/// the workspace and the store taken at that instant, loaded by a fresh
/// registry, gives a text the model of the pages' answers allows, with no
/// conflict, no merge, no update of the disk participant, nothing set aside
/// and no draft; and once the schedule ends, flush passes with nothing
/// injected write the confirmed text to the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_at_every_step_of_a_random_schedule_loads_what_the_pages_were_told() {
    let seeds: Vec<u64> = match env_u64("CHAN_TEST_CRASH_MODEL_SEED") {
        Some(seed) => vec![seed],
        None => {
            let count = env_u64("CHAN_TEST_CRASH_MODEL_SEEDS").unwrap_or(DEFAULT_SEEDS);
            (FIRST_SEED..FIRST_SEED + count).collect()
        }
    };
    let started = Instant::now();
    let (mut copies, mut ops) = (0, 0);
    let mut tally = Tally::default();
    let mut fatal = Vec::new();
    for &seed in &seeds {
        let outcome = Run::new(seed).await.run().await;
        copies += outcome.copies;
        ops += outcome.ops;
        tally.add(outcome.tally);
        println!(
            "crash model: seed {seed}: a document of {} bytes, {} operations, {} copies loaded, \
             {:?}",
            outcome.bytes, outcome.ops, outcome.copies, outcome.took
        );
        fatal.extend(outcome.failures);
    }
    println!(
        "crash model: {} seeds, {ops} operations, {copies} copies loaded, {:?}",
        seeds.len(),
        started.elapsed()
    );
    tally.print();
    for failure in &fatal {
        println!(
            "crash model: failing seed {}: operation {} ({}): {}, row {:?}; {}",
            failure.seed,
            failure.op,
            failure.at,
            failure.kind,
            failure.row,
            failure.got.lines().next().unwrap_or_default()
        );
    }
    assert!(
        fatal.is_empty(),
        "{}",
        fatal
            .iter()
            .map(|failure| failure.report.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}
