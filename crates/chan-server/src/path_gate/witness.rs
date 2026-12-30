//! What a test reads of one tenant's gate: every branch a row's resolver
//! took, every admit the control socket's dispatch minted, every admission
//! the gate granted, and every effect a typed operation applied without
//! one.
//!
//! The records are kept on the gate, so two tenants in one test never share
//! a log. A branch record and an effect record carry the nonce of the
//! request that caused them, which a test reads from the request's response,
//! so a record of another request cannot stand in for the one a test looks
//! for. A control command has no response to carry a nonce: a test reads
//! the nonce of a command's admit from the command's dispatch record.
//!
//! A test can also step into an operation that admits no path ([`Step`]):
//! the hook it sets on the gate's log runs between the operation's checks,
//! and between its read of the cell and its write, where a reset or an
//! import of another request would have to come in. And it can say what a
//! look outside the workspace answers at this gate, where the look would
//! otherwise read the machine the test runs on.

use std::sync::{Mutex, MutexGuard, PoisonError};

use super::http::Nonce;
use super::op::{ControlCommand, Source};
use super::Op;
use crate::route_authority::{Branch, OpId, TenantTable, Verb};

/// One branch a row's resolver took: the row, by its table and key, and
/// the branch. It is written where the row is consumed for the branch
/// ([`Row::leave`](super::Row::leave),
/// [`Row::admit_arm`](super::Row::admit_arm)), once the row's table has
/// said the branch is an arm the resolver may take that way. A row that
/// refuses the branch, and a request refused before its resolver took one,
/// leave none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BranchRecord {
    pub(crate) table: TenantTable,
    pub(crate) verb: Verb,
    pub(crate) path: &'static str,
    pub(crate) branch: Branch,
    /// The request the resolver ran for.
    pub(crate) nonce: Nonce,
}

/// One admit the control socket's dispatch minted: the command it was
/// dispatching, the nonce it drew for the admit and the generation the admit
/// carries. It is written where the admit's token is built, so a command
/// its dispatch answers without an admit leaves none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::path_gate) struct DispatchRecord {
    pub(in crate::path_gate) command: ControlCommand,
    /// The nonce the records of the command's operation carry.
    pub(in crate::path_gate) nonce: Nonce,
    pub(in crate::path_gate) generation: u64,
}

/// One admission the gate granted: what it was for, the keys it holds and
/// the generation it was made in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdmissionRecord {
    pub(in crate::path_gate) op: Op,
    pub(crate) keys: Vec<String>,
    pub(crate) generation: u64,
}

/// One effect a typed operation applied with no admission of a path, written
/// where the effect happens, after the operation's own checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffectRecord {
    /// The request the operation ran for.
    pub(crate) nonce: Nonce,
    /// The generation the operation's admit was minted in.
    pub(crate) generation: u64,
    pub(crate) effect: Effect,
}

/// What an effect was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    /// A write of a setting, or of state the workspace derives.
    Admin {
        op: OpId,
        setting: &'static str,
        value: String,
    },
    /// A pin of a draft, by its name and the lifetime id it was pinned
    /// under: what an operation reads or writes the draft's files under.
    DraftPin { name: String, id: String },
    /// A change to the draft store: the operation that made it, and the
    /// draft it wrote in, made or discarded, by its name and its lifetime
    /// id. The id is empty where a discard named a broken draft by none.
    Sidecar { op: OpId, draft: String, id: String },
    /// A window's layout blob written to the workspace's session store, or
    /// deleted from it: the operation, and the window's key.
    Session { op: OpId, key: String },
    /// A promotion's look at its source once the draft is staged, the draft
    /// by its name and lifetime id: whether the draft still stood as it was
    /// staged. The look applies nothing; its record places it among the
    /// promotion's admissions and its retirement.
    SourceCheck {
        draft: String,
        id: String,
        stands: bool,
    },
    /// A promotion's retirement of its draft, by the draft's name and
    /// lifetime id, with the target published: how it ended.
    Retirement {
        draft: String,
        id: String,
        outcome: RetirementOutcome,
    },
}

/// How a promotion's retirement of its draft ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetirementOutcome {
    /// The draft was removed.
    Retired,
    /// The draft had changed since the promotion read it, and was kept with
    /// its lifetime live.
    KeptChanged,
    /// The draft was gone, or its name held another lifetime.
    StaleDraft,
    /// The draft could not be moved out of the drafts directory, or, found
    /// changed once moved, could not be given a name there again.
    DraftBroken,
    /// The workspace failed otherwise.
    Failed,
}

/// Where an operation that admits no path is: between its checks
/// ([`TenantWorkspace::with_cell_in`](super::TenantWorkspace::with_cell_in))
/// or, for one that works with the cell let go, before its write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Its admit is verified, and it has looked at neither the gate's life
    /// nor the cell.
    Verified,
    /// It has judged the gate's life once, and has not read the cell.
    Judged,
    /// It holds the cell and has judged the gate's life under it: its
    /// effect is next.
    Checked,
    /// It has let the cell go with what its work needs of it: its last
    /// judge of the gate's life is next, and then its write.
    Released,
}

/// What a test runs at each step.
type StepHook = Box<dyn FnMut(Step) + Send>;

/// One gate's records, in the order they were written, and the hook a test
/// set on its operations' steps.
#[derive(Default)]
pub(crate) struct Log {
    records: Mutex<Records>,
    hook: Mutex<Option<StepHook>>,
    /// What a test said the look for an embedding model answers at this
    /// gate: whether the model is on disk. None leaves the look to the
    /// machine's model cache.
    #[cfg(feature = "embeddings")]
    model_look: Mutex<Option<bool>>,
}

/// The request or registry pass whose work acquired a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    Request { source: Source, op: OpId },
    Background { spawner: Spawner, pass: PassId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Spawner {
    DocFlusher,
    SceneFlusher,
    DocReconciler,
    SceneReconciler,
    Recoveries,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PassId(u64);

/// The vector index orders all observations at a gate, even where a socket
/// and the pass acting on its last detach run on different tasks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    Branch(BranchRecord),
    Dispatch(DispatchRecord),
    Admission {
        origin: Option<Origin>,
        record: AdmissionRecord,
    },
    Effect(EffectRecord),
    Fence {
        origin: Option<Origin>,
        expected: Option<u64>,
        began: u64,
    },
    Push {
        origin: Option<Origin>,
        generation: u64,
        attach_id: u64,
        path: String,
        version: u64,
    },
    Detach {
        origin: Option<Origin>,
        generation: u64,
        attach_id: u64,
        path: String,
        dirty: bool,
        asked: bool,
    },
    Sample {
        pass: PassId,
        path: String,
        flush_now: bool,
        due: bool,
    },
    Settled {
        pass: PassId,
        path: String,
        version: u64,
        generation: u64,
    },
}

pub(super) fn origin() -> Option<Origin> {
    super::detector::current().and_then(|scope| scope.origin())
}

pub(super) fn request(source: Source, op: OpId) {
    if let Some(scope) = super::detector::current() {
        scope.set_origin(Some(Origin::Request { source, op }));
    }
}

#[derive(Default)]
struct Records {
    timeline: Vec<Entry>,
    next_pass: u64,
    refused: Option<Refusal>,
}

/// A pass can finish inside a longer operation. Restore its caller's
/// attribution even on cancellation.
pub(super) struct Pass {
    scope: std::sync::Arc<super::detector::Scope>,
    prior: Option<Origin>,
}

impl Drop for Pass {
    fn drop(&mut self) {
        self.scope.set_origin(self.prior);
    }
}

struct Refusal {
    skip: usize,
    remaining: Option<usize>,
}

impl Refusal {
    fn refuses(&mut self) -> bool {
        if self.skip > 0 {
            self.skip -= 1;
            return false;
        }
        match &mut self.remaining {
            Some(0) => false,
            Some(n) => {
                *n -= 1;
                true
            }
            None => true,
        }
    }
}

impl Log {
    fn records(&self) -> MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hook(&self) -> MutexGuard<'_, Option<StepHook>> {
        self.hook.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `hook` at each step of every operation at this gate that admits
    /// no path, from now on. The gate owns the hook: one that holds the gate
    /// holds it weakly.
    pub(crate) fn on_step(&self, hook: impl FnMut(Step) + Send + 'static) {
        *self.hook() = Some(Box::new(hook));
    }

    /// Answer every look for an embedding model at this gate, from now on,
    /// as though the model were on disk (`on_disk`) or were not, whatever
    /// the machine's model cache holds.
    #[cfg(feature = "embeddings")]
    pub(crate) fn say_model_look(&self, on_disk: bool) {
        *self
            .model_look
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(on_disk);
    }

    /// What a test said the look for an embedding model answers at this
    /// gate, where it said so.
    #[cfg(feature = "embeddings")]
    pub(in crate::path_gate) fn model_look(&self) -> Option<bool> {
        *self
            .model_look
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// An operation is at `step`: run the test's hook, where it set one. The
    /// hook is out of its slot while it runs, so it may read the records.
    pub(in crate::path_gate) fn step(&self, step: Step) {
        let Some(mut hook) = self.hook().take() else {
            return;
        };
        hook(step);
        let mut slot = self.hook();
        if slot.is_none() {
            *slot = Some(hook);
        }
    }

    pub(super) fn record(&self, entry: Entry) {
        self.records().timeline.push(entry);
    }

    pub(super) fn timeline(&self) -> Vec<Entry> {
        self.records().timeline.clone()
    }

    /// A reset or import runs passes on behalf of its own request.
    pub(super) fn pass(&self, spawner: Spawner) -> Option<Pass> {
        let scope = super::detector::current()?;
        let prior = scope.origin();
        if matches!(prior, Some(Origin::Request { .. })) {
            return None;
        }
        let mut records = self.records();
        records.next_pass += 1;
        scope.set_origin(Some(Origin::Background {
            spawner,
            pass: PassId(records.next_pass),
        }));
        Some(Pass { scope, prior })
    }

    /// Count grants from one. A range with no end also refuses retries.
    pub(super) fn refuse_admissions(&self, from: usize, count: Option<usize>) {
        assert!(from > 0);
        self.records().refused = Some(Refusal {
            skip: from - 1,
            remaining: count,
        });
    }

    pub(super) fn stop_refusing(&self) {
        self.records().refused = None;
    }

    pub(super) fn branch(&self, record: BranchRecord) {
        self.record(Entry::Branch(record));
    }

    pub(super) fn dispatch(&self, record: DispatchRecord) {
        self.record(Entry::Dispatch(record));
    }

    /// The refusal and the grant share one position in the order of attempts.
    #[must_use]
    pub(super) fn admission(&self, op: Op, keys: &[String], generation: u64) -> bool {
        let mut records = self.records();
        if records.refused.as_mut().is_some_and(Refusal::refuses) {
            return false;
        }
        records.timeline.push(Entry::Admission {
            origin: origin(),
            record: AdmissionRecord {
                op,
                keys: keys.to_vec(),
                generation,
            },
        });
        true
    }

    pub(super) fn effect(&self, record: EffectRecord) {
        self.record(Entry::Effect(record));
    }

    fn select<T>(&self, pick: impl Fn(&Entry) -> Option<T>) -> Vec<T> {
        self.records().timeline.iter().filter_map(pick).collect()
    }

    pub(crate) fn branches(&self) -> Vec<BranchRecord> {
        self.select(|entry| match entry {
            Entry::Branch(record) => Some(record.clone()),
            _ => None,
        })
    }

    pub(crate) fn branches_of(&self, nonce: Nonce) -> Vec<BranchRecord> {
        self.branches()
            .into_iter()
            .filter(|r| r.nonce == nonce)
            .collect()
    }

    pub(super) fn dispatches(&self) -> Vec<DispatchRecord> {
        self.select(|entry| match entry {
            Entry::Dispatch(record) => Some(record.clone()),
            _ => None,
        })
    }

    pub(crate) fn admissions(&self) -> Vec<AdmissionRecord> {
        self.select(|entry| match entry {
            Entry::Admission { record, .. } => Some(record.clone()),
            _ => None,
        })
    }

    pub(super) fn admission_origins(&self) -> Vec<(Origin, AdmissionRecord)> {
        self.select(|entry| match entry {
            Entry::Admission {
                origin: Some(origin),
                record,
            } => Some((*origin, record.clone())),
            _ => None,
        })
    }

    pub(super) fn admissions_of(&self, nonce: Nonce) -> Vec<AdmissionRecord> {
        self.select(|entry| match entry {
            Entry::Admission {
                origin: Some(Origin::Request { source, .. }),
                record,
            } if source.nonce() == nonce => Some(record.clone()),
            _ => None,
        })
    }

    pub(crate) fn effects(&self) -> Vec<EffectRecord> {
        self.select(|entry| match entry {
            Entry::Effect(record) => Some(record.clone()),
            _ => None,
        })
    }

    pub(crate) fn effects_of(&self, nonce: Nonce) -> Vec<EffectRecord> {
        self.effects()
            .into_iter()
            .filter(|r| r.nonce == nonce)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{top_level, PathGate};
    use super::*;

    #[test]
    fn the_timeline_holds_every_record_in_the_order_written() {
        let log = Log::default();
        let nonce = Nonce(17);
        let branch = BranchRecord {
            table: TenantTable::Workspace,
            verb: Verb::Get,
            path: "/api/fs/{*path}",
            branch: Branch::Workspace,
            nonce,
        };
        let effect = EffectRecord {
            nonce,
            generation: 1,
            effect: Effect::DraftPin {
                name: "draft".into(),
                id: "lifetime".into(),
            },
        };
        log.branch(branch.clone());
        assert!(log.admission(Op::Read, &["first".into()], 1));
        log.effect(effect.clone());
        assert!(log.admission(Op::Write, &["last".into()], 1));
        assert_eq!(log.branches_of(nonce), std::slice::from_ref(&branch));
        assert_eq!(log.effects_of(nonce), std::slice::from_ref(&effect));
        let first = AdmissionRecord {
            op: Op::Read,
            keys: vec!["first".into()],
            generation: 1,
        };
        let last = AdmissionRecord {
            op: Op::Write,
            keys: vec!["last".into()],
            generation: 1,
        };
        assert_eq!(log.admissions(), [first.clone(), last.clone()]);
        assert_eq!(
            log.timeline(),
            [
                Entry::Branch(branch),
                Entry::Admission {
                    origin: None,
                    record: first
                },
                Entry::Effect(effect),
                Entry::Admission {
                    origin: None,
                    record: last
                },
            ]
        );
    }

    /// Each lease the gate grants, waited for or not, leaves its record, so
    /// a test that finds none knows no path was admitted.
    #[tokio::test]
    async fn the_gate_records_each_admission_it_grants() {
        let gate = PathGate::enabled();
        assert_eq!(gate.test_witness().admissions(), []);
        let waited =
            top_level(gate.admit(Op::Read, gate.test_generation(), vec!["a.md".into()], None))
                .await
                .expect("admitted");
        drop(waited);
        let tried =
            top_level(async { gate.try_admit(Op::Flush, gate.test_generation(), "b.md") }).await;
        assert!(tried.is_some());
        assert_eq!(
            gate.test_witness().admissions(),
            [
                AdmissionRecord {
                    op: Op::Read,
                    keys: vec!["a.md".into()],
                    generation: 0,
                },
                AdmissionRecord {
                    op: Op::Flush,
                    keys: vec!["b.md".into()],
                    generation: 0,
                },
            ]
        );
        // An admission that is refused leaves none.
        gate.test_close();
        assert!(
            top_level(gate.admit(Op::Read, gate.test_generation(), vec!["c.md".into()], None))
                .await
                .is_err()
        );
        assert_eq!(gate.test_witness().admissions().len(), 2);
    }
}
