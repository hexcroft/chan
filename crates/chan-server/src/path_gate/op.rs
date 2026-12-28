//! Typed operations: who may run one, and the admit that lets it run.
//!
//! Each operation on a tenant's workspace has a marker type here, tied to
//! its [`OpId`] and to the request input it runs on. An [`Admit`] is the
//! right to run exactly one operation once: its type names the operation,
//! and it carries where it was minted, the gate and generation it was minted
//! in, and the input bound to it. Only this module tree mints one, and an
//! operation's first act is [`Admit::verify`].

use std::marker::PhantomData;
use std::sync::{Arc, Weak};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::http::{Nonce, RowKey};
use super::{Binding, PathGate, TenantWorkspace};
use crate::route_authority::{self, Arm, ArmEffect, Branch, OpId, RouteEffect, TenantTable};
use crate::state::StateAccessError;

mod sealed {
    pub trait Sealed {}
}

/// A typed operation's marker: its identity in the route tables and the
/// request input its admit binds. Implemented only here, for the markers
/// below, and never constructed: a marker is a name, not a value.
pub(crate) trait TypedOp: sealed::Sealed + Sized + 'static {
    /// The operation, as the rows that run it name it.
    const ID: OpId;
    /// What of the request the operation runs on; the unit type for one
    /// that takes nothing.
    type Input;
}

/// An operation a route's row names: an HTTP request may be admitted to it.
pub(crate) trait HttpOp: TypedOp {}

/// Queue a full rebuild of the workspace's index.
pub(crate) struct RequestRebuild(());

impl sealed::Sealed for RequestRebuild {}

impl TypedOp for RequestRebuild {
    const ID: OpId = OpId::RequestRebuild;
    type Input = ();
}

impl HttpOp for RequestRebuild {}

/// Where an admit was minted.
#[derive(Clone, Copy, Debug)]
pub(in crate::path_gate) enum Source {
    /// By a route's mint: the table and row of the request, the branch its
    /// resolver took (none for a row of one operation), and the request's
    /// nonce.
    Http {
        table: TenantTable,
        row: RowKey,
        branch: Option<Branch>,
        nonce: Nonce,
    },
}

/// The right to run the operation `O` once, on the input bound to it.
///
/// It cannot be cloned, converted into an admit of another operation, or
/// built outside this module tree, and the operation that takes it checks
/// it against its own tenant before anything else ([`Self::verify`]).
pub(crate) struct Admit<O: TypedOp> {
    op: PhantomData<O>,
    source: Source,
    gate: Weak<PathGate>,
    expected: u64,
    input: O::Input,
}

impl<O: HttpOp> Admit<O> {
    /// The admit of a request to `row` of `table`, minted in `binding`'s
    /// gate and generation, on `input`.
    pub(in crate::path_gate) fn from_row(
        table: TenantTable,
        row: RowKey,
        branch: Option<Branch>,
        nonce: Nonce,
        binding: Binding,
        input: O::Input,
    ) -> Self {
        Self {
            op: PhantomData,
            source: Source::Http {
                table,
                row,
                branch,
                nonce,
            },
            gate: binding.gate,
            expected: binding.generation,
            input,
        }
    }
}

impl<O: TypedOp> Admit<O> {
    /// What an operation does first: check that this admit is `tenant`'s
    /// own and names this operation, and take what it binds.
    ///
    /// The gate comes first: an admit minted by another tenant is refused
    /// whatever else it says. Then the source: an HTTP admit must name a row
    /// of its table whose effect, on the branch it took, runs `O`. Either
    /// failure is [`OpRefused::Identity`], with nothing applied.
    pub(in crate::path_gate) fn verify(
        self,
        tenant: &TenantWorkspace,
    ) -> Result<Admitted<O>, OpRefused> {
        let own_gate = std::ptr::eq(self.gate.as_ptr(), Arc::as_ptr(&tenant.gate));
        let Source::Http {
            table,
            row,
            branch,
            nonce,
        } = self.source;
        let effect = route_authority::row(table.rows(), row.verb, row.path).map(|row| row.3);
        let names_op = match effect {
            Some(RouteEffect::Gated(op)) => branch.is_none() && op == O::ID,
            Some(RouteEffect::Mixed(arms)) => branch.is_some_and(|taken| {
                arms.iter().any(|Arm(arm, effect)| {
                    *arm == taken
                        && match effect {
                            ArmEffect::Gated(op) | ArmEffect::Pinned(op) => *op == O::ID,
                            ArmEffect::External(_)
                            | ArmEffect::Control
                            | ArmEffect::Forward
                            | ArmEffect::Refuse => false,
                        }
                })
            }),
            Some(
                RouteEffect::Read
                | RouteEffect::External(_)
                | RouteEffect::Control
                | RouteEffect::Static
                | RouteEffect::HostAdmin,
            )
            | None => false,
        };
        if !own_gate || !names_op {
            tracing::error!(
                op = ?O::ID,
                ?table,
                verb = ?row.verb,
                path = row.path,
                ?branch,
                nonce = nonce.0,
                own_gate,
                "admit refused: not this tenant's, or not this operation's"
            );
            return Err(OpRefused::Identity);
        }
        Ok(Admitted {
            input: self.input,
            expected: self.expected,
            #[cfg(test)]
            source: self.source,
        })
    }
}

/// What a verified admit hands its operation: the input bound to it and the
/// generation it was minted in, which every later check of the gate is made
/// against.
pub(in crate::path_gate) struct Admitted<O: TypedOp> {
    pub(in crate::path_gate) input: O::Input,
    pub(in crate::path_gate) expected: u64,
    /// Where the admit was minted, for the records tests read.
    #[cfg(test)]
    pub(in crate::path_gate) source: Source,
}

/// Why a typed operation did not run. It applied nothing.
#[derive(Debug)]
pub(crate) enum OpRefused {
    /// The admit was not this tenant's, or not this operation's on the row
    /// it names: an invariant broken, never a caller's mistake.
    Identity,
    /// The gate is closed, or no longer in the generation the admit was
    /// minted in. The request can be sent again as it was.
    Busy,
    /// The workspace cell is held, empty or being filled again.
    State(StateAccessError),
}

impl IntoResponse for OpRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Identity => crate::error::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "operation identity mismatch".into(),
            ),
            Self::Busy => crate::error::path_busy_response(),
            Self::State(error) => crate::error::err_state(&error),
        }
    }
}

impl TenantWorkspace {
    /// The check an operation that admits no path makes immediately before
    /// its effect: the gate is open, in the generation the operation's admit
    /// was minted in. It reads the gate's life and never the cell, so a held
    /// cell cannot hide a generation that moved on.
    pub(in crate::path_gate) fn open_in(&self, expected: u64) -> Result<(), OpRefused> {
        let (generation, open) = self.gate.sampled();
        if open && generation == expected {
            Ok(())
        } else {
            Err(OpRefused::Busy)
        }
    }
}
