//! What a test reads of one tenant's gate: every admission the gate
//! granted, and every effect a typed operation applied without one.
//!
//! The records are kept on the gate, so two tenants in one test never share
//! a log. An effect record carries the nonce of the request that caused it,
//! which a test reads from the request's response, so an effect of another
//! request cannot stand in for the one a test looks for.

use std::sync::{Mutex, MutexGuard, PoisonError};

use super::http::Nonce;
use super::Op;
use crate::route_authority::OpId;

/// One admission the gate granted: what it was for, the keys it holds and
/// the generation it was made in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdmissionRecord {
    pub(crate) op: Op,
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
}

/// One gate's records, in the order they were written.
#[derive(Default)]
pub(crate) struct Log(Mutex<Records>);

#[derive(Default)]
struct Records {
    admissions: Vec<AdmissionRecord>,
    effects: Vec<EffectRecord>,
}

impl Log {
    fn records(&self) -> MutexGuard<'_, Records> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note an admission the gate granted.
    pub(in crate::path_gate) fn admission(&self, op: Op, keys: &[String], generation: u64) {
        self.records().admissions.push(AdmissionRecord {
            op,
            keys: keys.to_vec(),
            generation,
        });
    }

    /// Note an effect applied with no admission.
    pub(in crate::path_gate) fn effect(&self, record: EffectRecord) {
        self.records().effects.push(record);
    }

    /// Every admission the gate granted so far.
    pub(crate) fn admissions(&self) -> Vec<AdmissionRecord> {
        self.records().admissions.clone()
    }

    /// Every effect recorded so far, whatever its request.
    pub(crate) fn effects(&self) -> Vec<EffectRecord> {
        self.records().effects.clone()
    }

    /// The effects recorded for the request `nonce` names.
    pub(crate) fn effects_of(&self, nonce: Nonce) -> Vec<EffectRecord> {
        self.records()
            .effects
            .iter()
            .filter(|record| record.nonce == nonce)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{top_level, PathGate};
    use super::*;

    /// Each lease the gate grants, waited for or not, leaves its record, so
    /// a test that finds none knows no path was admitted.
    #[tokio::test]
    async fn the_gate_records_each_admission_it_grants() {
        let gate = PathGate::enabled();
        assert_eq!(gate.test_witness().admissions(), []);
        let waited = top_level(gate.admit(Op::Read, vec!["a.md".into()], None))
            .await
            .expect("admitted");
        drop(waited);
        let tried = top_level(async { gate.try_admit(Op::Flush, "b.md") }).await;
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
        assert!(top_level(gate.admit(Op::Read, vec!["c.md".into()], None))
            .await
            .is_err());
        assert_eq!(gate.test_witness().admissions().len(), 2);
    }
}
