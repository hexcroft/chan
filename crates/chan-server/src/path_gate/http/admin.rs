//! Typed operations on a workspace's settings and on the state it derives
//! from its own files. None admits a path at the gate: each checks its admit
//! and then reads the cell once, in the generation the admit was minted in
//! ([`TenantWorkspace::with_cell_in`]).
//!
//! An effect that is quick and waits for nothing, a rebuild asked of the
//! indexer, runs under that read of the cell. Every other effect is a write
//! to the disk, and its operation takes what it needs out of the cell, the
//! workspace, the indexer where it asks a rebuild, and the view its handler
//! answers from, lets the cell go, takes its own looks, which write nothing,
//! and judges the gate's life once more immediately before the write, on the
//! thread that writes. A gate that closed or left the admit's generation
//! refuses the operation as busy at either point, with nothing written. The
//! handler takes no look at the cell of its own: it shapes its answer from
//! what the operation hands back.
//!
//! Each operation blocks, and its handler runs it on the blocking pool.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
#[cfg(feature = "embeddings")]
use chan_workspace::index::embeddings::{resolve_model, EmbedError};
use chan_workspace::{ChanError, DashboardConfig};

#[cfg(test)]
use super::super::op::TypedOp;
use super::super::op::{
    Admit, Admitted, ClearScreensaverPin, OpRefused, PreflightDecision, RequestRebuild,
    SetExcludedDirs, SetReports, SetScreensaver, SetScreensaverPin, Source,
};
#[cfg(feature = "embeddings")]
use super::super::op::{DownloadSemanticModel, SetSemantic, SetSemanticModel};
use super::super::read::WorkspaceReadView;
#[cfg(test)]
use super::super::witness::{Effect, EffectRecord, Step};
use super::super::TenantWorkspace;
use super::RowKey;
use crate::error::{err, err_from};
#[cfg(test)]
use crate::route_authority::OpId;
use crate::route_authority::Verb;
use crate::routes::excluded_dirs::{
    refused_backslash_entry, BackslashRefusal, BACKSLASH_SEPARATES,
};
use crate::routes::preflight::DecisionBody;

/// Why a settings operation did not end well.
#[derive(Debug)]
pub(crate) enum AdminRefused {
    /// Refused, with nothing applied.
    Op(OpRefused),
    /// The workspace's own error.
    Failed(ChanError),
}

impl From<OpRefused> for AdminRefused {
    fn from(refused: OpRefused) -> Self {
        Self::Op(refused)
    }
}

impl From<ChanError> for AdminRefused {
    fn from(error: ChanError) -> Self {
        Self::Failed(error)
    }
}

impl IntoResponse for AdminRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Op(refused) => refused.into_response(),
            Self::Failed(error) => err_from(&error),
        }
    }
}

/// Why the excluded directory names were not replaced.
#[derive(Debug)]
pub(crate) enum ExcludedDirsRefused {
    /// Refused, with nothing applied.
    Op(OpRefused),
    /// A name that holds a backslash cannot be taken: nothing was stored.
    Name(BackslashRefusal),
    /// The workspace's own error.
    Failed(ChanError),
}

impl From<OpRefused> for ExcludedDirsRefused {
    fn from(refused: OpRefused) -> Self {
        Self::Op(refused)
    }
}

impl From<ChanError> for ExcludedDirsRefused {
    fn from(error: ChanError) -> Self {
        Self::Failed(error)
    }
}

impl IntoResponse for ExcludedDirsRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Op(refused) => refused.into_response(),
            Self::Name(refusal) => err(StatusCode::BAD_REQUEST, refusal.message()),
            Self::Failed(error) => err_from(&error),
        }
    }
}

/// A boot decision as it was applied, with the view of the cell it was
/// applied to: what the route answers from.
pub(crate) enum Decided {
    /// A rebuild of the index was asked.
    Rebuilt(WorkspaceReadView),
    /// The embedding model is to be fetched. The fetch is the route's: it
    /// writes the machine's model cache and nothing of the workspace.
    #[cfg(feature = "embeddings")]
    Download(WorkspaceReadView),
    /// The workspace was put back to keyword search.
    #[cfg(feature = "embeddings")]
    Skipped(WorkspaceReadView),
}

impl Decided {
    /// The view of the cell the decision was applied to.
    pub(crate) fn view(&self) -> &WorkspaceReadView {
        match self {
            Self::Rebuilt(view) => view,
            #[cfg(feature = "embeddings")]
            Self::Download(view) | Self::Skipped(view) => view,
        }
    }

    /// Whether the decision leaves the route a model to fetch.
    #[cfg(feature = "embeddings")]
    pub(crate) fn fetches_model(&self) -> bool {
        matches!(self, Self::Download(_))
    }
}

/// Why a boot decision was not applied.
#[derive(Debug)]
pub(crate) enum DecisionRefused {
    /// Refused, with nothing applied.
    Op(OpRefused),
    /// The step named has nothing to decide.
    UnknownStep(String),
    /// The step does not offer the choice.
    UnknownChoice { step: &'static str, choice: String },
    /// The workspace's own error.
    #[cfg(feature = "embeddings")]
    Failed(ChanError),
}

impl From<OpRefused> for DecisionRefused {
    fn from(refused: OpRefused) -> Self {
        Self::Op(refused)
    }
}

#[cfg(feature = "embeddings")]
impl From<ChanError> for DecisionRefused {
    fn from(error: ChanError) -> Self {
        Self::Failed(error)
    }
}

impl IntoResponse for DecisionRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Op(refused) => refused.into_response(),
            Self::UnknownStep(step) => err(
                StatusCode::BAD_REQUEST,
                format!("no pending pre-flight decision for step {step:?}"),
            ),
            Self::UnknownChoice { step, choice } => err(
                StatusCode::BAD_REQUEST,
                format!("unknown choice {choice:?} for pre-flight step {step:?}"),
            ),
            #[cfg(feature = "embeddings")]
            Self::Failed(error) => err_from(&error),
        }
    }
}

/// Why the workspace's semantic search was not turned on or off.
#[cfg(feature = "embeddings")]
#[derive(Debug)]
pub(crate) enum SemanticRefused {
    /// Refused, with nothing applied.
    Op(OpRefused),
    /// The workspace's embedding model is not on disk, so semantic search
    /// is not turned on: nothing was written.
    ModelNotDownloaded { model: String, error: EmbedError },
    /// The workspace's own error.
    Failed(ChanError),
}

#[cfg(feature = "embeddings")]
impl From<OpRefused> for SemanticRefused {
    fn from(refused: OpRefused) -> Self {
        Self::Op(refused)
    }
}

#[cfg(feature = "embeddings")]
impl From<ChanError> for SemanticRefused {
    fn from(error: ChanError) -> Self {
        Self::Failed(error)
    }
}

#[cfg(feature = "embeddings")]
impl IntoResponse for SemanticRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Op(refused) => refused.into_response(),
            Self::ModelNotDownloaded { model, error } => {
                crate::routes::index::model_not_downloaded_response(model, &error)
            }
            Self::Failed(error) => err_from(&error),
        }
    }
}

/// The row that turns the code report on, and the row that turns it off.
const REPORTS_ENABLE: &str = "/api/index/reports/enable";
const REPORTS_DISABLE: &str = "/api/index/reports/disable";

/// The row that turns semantic search on, and the row that turns it off.
#[cfg(feature = "embeddings")]
const SEMANTIC_ENABLE: &str = "/api/index/semantic/enable";
#[cfg(feature = "embeddings")]
const SEMANTIC_DISABLE: &str = "/api/index/semantic/disable";

/// On or off, as the row of an admit of a toggle says: `on` and `off` are
/// the paths of the two `POST` rows that run the toggle, and the row the
/// admit was minted for is one of them. Any other row is
/// [`OpRefused::Identity`]: the table gave the toggle a row it has no value
/// for.
fn toggle_of(source: Source, on: &'static str, off: &'static str) -> Result<bool, OpRefused> {
    match source {
        Source::Http {
            row: RowKey {
                verb: Verb::Post,
                path,
            },
            ..
        } if path == on => Ok(true),
        Source::Http {
            row: RowKey {
                verb: Verb::Post,
                path,
            },
            ..
        } if path == off => Ok(false),
        Source::Http {
            row: RowKey { verb, path },
            ..
        } => {
            tracing::error!(?verb, path, "a toggle's admit names a row with no value");
            Err(OpRefused::Identity)
        }
        Source::Mcp { tool, .. } => {
            tracing::error!(?tool, "a toggle's admit names a hosted tool and no row");
            Err(OpRefused::Identity)
        }
        Source::Control { command, .. } => {
            tracing::error!(
                ?command,
                "a toggle's admit names a control command and no row"
            );
            Err(OpRefused::Identity)
        }
    }
}

impl TenantWorkspace {
    /// The last judge of an operation that let the cell go to do its work:
    /// whether the gate is still open in `expected`, asked immediately
    /// before the operation's write, on the thread that writes.
    fn open_before_write(&self, expected: u64) -> Result<(), OpRefused> {
        #[cfg(test)]
        self.gate.test_witness().step(Step::Released);
        self.open_in(expected)
    }

    /// Note the effect an operation applied for the request `source` names,
    /// in `generation`, the generation its admit was minted in.
    #[cfg(test)]
    fn wrote(
        &self,
        source: Source,
        generation: u64,
        op: OpId,
        setting: &'static str,
        value: impl Into<String>,
    ) {
        self.gate.test_witness().effect(EffectRecord {
            nonce: source.nonce(),
            generation,
            effect: Effect::Admin {
                op,
                setting,
                value: value.into(),
            },
        });
    }

    /// Queue a full rebuild of the workspace's search index and graph with
    /// the indexer of the cell as it is now. The rebuild itself runs in the
    /// background; this answers once it is queued.
    ///
    /// Refused with nothing queued: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the generation
    /// the admit was minted in, and a cell that is held or empty in that
    /// generation. The request is queued with the cell held, so a request
    /// minted before a reset or an import never reaches the indexer of the
    /// workspace that came after its own, nor its own workspace once a
    /// reset has put it back.
    pub(crate) fn op_request_rebuild(&self, admit: Admit<RequestRebuild>) -> Result<(), OpRefused> {
        let Admitted {
            input: (),
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        self.with_cell_in(expected, |cell| {
            cell.indexer.request_rebuild();
            #[cfg(test)]
            self.wrote(source, expected, RequestRebuild::ID, "index", "rebuild");
        })
    }

    /// Turn the workspace's code report on or off, as the row the admit was
    /// minted for says, and tell the indexer of the same cell, which lets
    /// go of the scan it runs for a report that is turned off. It answers
    /// the value it wrote.
    ///
    /// Refused with nothing written: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the admit's
    /// generation, before the cell is read or before the write, and a cell
    /// that is held or empty in that generation.
    pub(crate) fn op_set_reports(&self, admit: Admit<SetReports>) -> Result<bool, AdminRefused> {
        let Admitted {
            input: (),
            expected,
            source,
        } = admit.verify(self)?;
        let enabled = toggle_of(source, REPORTS_ENABLE, REPORTS_DISABLE)?;
        let (workspace, indexer) = self.with_cell_in(expected, |cell| {
            (Arc::clone(&cell.workspace), Arc::clone(&cell.indexer))
        })?;
        self.open_before_write(expected)?;
        workspace.set_reports_enabled(enabled)?;
        indexer.reports.toggle(enabled);
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            SetReports::ID,
            "reports_enabled",
            enabled.to_string(),
        );
        Ok(enabled)
    }

    /// Write the screensaver settings the request names and answer the
    /// workspace's dashboard config as the write left it.
    ///
    /// Refused with nothing written: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the admit's
    /// generation, before the cell is read or before the write, and a cell
    /// that is held or empty in that generation.
    pub(crate) fn op_set_screensaver(
        &self,
        admit: Admit<SetScreensaver>,
    ) -> Result<DashboardConfig, AdminRefused> {
        let Admitted {
            input,
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        let workspace = self.with_cell_in(expected, |cell| Arc::clone(&cell.workspace))?;
        self.open_before_write(expected)?;
        let config =
            workspace.update_screensaver(input.enabled, input.timeout_secs, input.theme)?;
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            SetScreensaver::ID,
            "screensaver",
            format!(
                "enabled={:?} timeout_secs={:?} theme={:?}",
                input.enabled, input.timeout_secs, input.theme
            ),
        );
        Ok(config)
    }

    /// Store `hash`, the admit's input, as the screensaver's PIN hash, over
    /// any the workspace holds, and answer the view of the cell it was
    /// stored in.
    ///
    /// Refused with nothing written: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the admit's
    /// generation, before the cell is read or before the write, and a cell
    /// that is held or empty in that generation.
    pub(crate) fn op_set_screensaver_pin(
        &self,
        admit: Admit<SetScreensaverPin>,
    ) -> Result<WorkspaceReadView, AdminRefused> {
        let Admitted {
            input: hash,
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        let (workspace, view) = self.with_cell_in(expected, |cell| {
            (Arc::clone(&cell.workspace), self.view_in(cell, expected))
        })?;
        self.open_before_write(expected)?;
        workspace.set_screensaver_pin_hash(Some(hash))?;
        // The record says that a hash was stored and never which.
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            SetScreensaverPin::ID,
            "screensaver_pin",
            "set",
        );
        Ok(view)
    }

    /// Clear the screensaver's PIN hash and answer the view of the cell it
    /// was cleared in.
    ///
    /// Refused with nothing written: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the admit's
    /// generation, before the cell is read or before the write, and a cell
    /// that is held or empty in that generation.
    pub(crate) fn op_clear_screensaver_pin(
        &self,
        admit: Admit<ClearScreensaverPin>,
    ) -> Result<WorkspaceReadView, AdminRefused> {
        let Admitted {
            input: (),
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        let (workspace, view) = self.with_cell_in(expected, |cell| {
            (Arc::clone(&cell.workspace), self.view_in(cell, expected))
        })?;
        self.open_before_write(expected)?;
        workspace.set_screensaver_pin_hash(None)?;
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            ClearScreensaverPin::ID,
            "screensaver_pin",
            "cleared",
        );
        Ok(view)
    }

    /// Replace the directory names the workspace's own walk skips with the
    /// second half of the admit's input, the names as they are stored, and
    /// ask the indexer of the same cell for a rebuild, so search and the
    /// graph take the same names up. It answers the view of that cell.
    ///
    /// Its look comes first and writes nothing: a name that holds a
    /// backslash, among the names as they were sent, is taken only where
    /// the workspace stores it already or a directory of the tree has it,
    /// which a walk of the tree answers. The write refreshes a warm code
    /// report, a second walk. Both can be long, and the gate's life is
    /// judged again between them.
    ///
    /// The names and the rebuild are of the one cell the operation read: the
    /// rebuild is asked of the indexer taken with the workspace the names
    /// are stored in, with no other look at the cell, so a cell that is held
    /// once the operation let it go leaves no names stored with their
    /// rebuild skipped.
    ///
    /// Refused with nothing written and no rebuild asked: an admit that is
    /// not this tenant's own for this operation, a gate that is closed or
    /// has left the admit's generation, before the cell is read or before
    /// the write, a cell that is held or empty in that generation, and a
    /// name the look refuses.
    pub(crate) fn op_set_excluded_dirs(
        &self,
        admit: Admit<SetExcludedDirs>,
    ) -> Result<WorkspaceReadView, ExcludedDirsRefused> {
        let Admitted {
            input: (sent, dirs),
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        let (workspace, indexer, view) = self.with_cell_in(expected, |cell| {
            (
                Arc::clone(&cell.workspace),
                Arc::clone(&cell.indexer),
                self.view_in(cell, expected),
            )
        })?;
        let refusal =
            refused_backslash_entry(&view, &sent, BACKSLASH_SEPARATES, view.directory_names())?;
        if let Some(refusal) = refusal {
            return Err(ExcludedDirsRefused::Name(refusal));
        }
        #[cfg(test)]
        let stored = format!("{dirs:?}");
        self.open_before_write(expected)?;
        workspace.set_excluded_dirs(dirs)?;
        // The warm report has already been rescanned. Search and graph
        // converge through the indexer's separate rebuild worker.
        indexer.request_rebuild();
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            SetExcludedDirs::ID,
            "excluded_dirs",
            stored,
        );
        Ok(view)
    }

    /// Apply the boot decision the admit's input names and answer it with
    /// the view of the cell it was applied to.
    ///
    /// A step with nothing to decide and, for the `index` step, a choice it
    /// does not offer are refused before the cell is read. `index` with
    /// `rebuild` asks the indexer of the cell for a full rebuild, under the
    /// read of the cell, as [`Self::op_request_rebuild`] does. With the
    /// `embeddings` feature the `model` step reads the cell and then takes
    /// its choice: `skip` puts the workspace back to keyword search, a
    /// write that bins the vector store, behind a last judge of the gate's
    /// life; `download` writes nothing and leaves the fetch to the route;
    /// any other choice is refused.
    ///
    /// Refused with nothing applied: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the admit's
    /// generation, before the cell is read or before a write, and a cell
    /// that is held or empty in that generation.
    pub(crate) fn op_preflight_decision(
        &self,
        admit: Admit<PreflightDecision>,
    ) -> Result<Decided, DecisionRefused> {
        let Admitted {
            input: DecisionBody { step, choice },
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        match step.as_str() {
            "index" => {
                if choice != "rebuild" {
                    return Err(DecisionRefused::UnknownChoice {
                        step: "index",
                        choice,
                    });
                }
                let view = self.with_cell_in(expected, |cell| {
                    cell.indexer.request_rebuild();
                    #[cfg(test)]
                    self.wrote(source, expected, PreflightDecision::ID, "index", "rebuild");
                    self.view_in(cell, expected)
                })?;
                Ok(Decided::Rebuilt(view))
            }
            #[cfg(feature = "embeddings")]
            "model" => {
                let (workspace, view) = self.with_cell_in(expected, |cell| {
                    (Arc::clone(&cell.workspace), self.view_in(cell, expected))
                })?;
                match choice.as_str() {
                    "download" => {
                        #[cfg(test)]
                        self.wrote(source, expected, PreflightDecision::ID, "model", "download");
                        Ok(Decided::Download(view))
                    }
                    "skip" => {
                        self.open_before_write(expected)?;
                        workspace.set_semantic_enabled(false)?;
                        #[cfg(test)]
                        self.wrote(source, expected, PreflightDecision::ID, "model", "skip");
                        Ok(Decided::Skipped(view))
                    }
                    _ => Err(DecisionRefused::UnknownChoice {
                        step: "model",
                        choice,
                    }),
                }
            }
            _ => Err(DecisionRefused::UnknownStep(step)),
        }
    }

    /// Whether the embedding model `model` is on disk, as the resolver
    /// every reader of the machine's model cache asks answers. A test that
    /// said what this look answers at the tenant's own gate is answered
    /// that instead, so no test's outcome hangs on what the machine holds.
    #[cfg(feature = "embeddings")]
    fn model_on_disk(&self, model: &str) -> Result<(), EmbedError> {
        #[cfg(test)]
        {
            use chan_workspace::index::embeddings::{global_models_dir, repo_dir_name};

            match self.gate.test_witness().model_look() {
                Some(true) => return Ok(()),
                Some(false) => {
                    return Err(EmbedError::ModelNotDownloaded {
                        model_id: model.to_owned(),
                        expected_dir: global_models_dir().join(repo_dir_name(model)),
                    })
                }
                None => {}
            }
        }
        resolve_model(model).map(|_| ())
    }

    /// Turn the workspace's semantic search on or off, as the row the admit
    /// was minted for says, and answer the view of the cell it was written
    /// in.
    ///
    /// Turning it on has a look first, which writes nothing: the
    /// workspace's embedding model must be on disk, and one that is not
    /// refuses the request with the flag as it was. Once the flag is on,
    /// the indexer of the same cell is asked for a rebuild from scratch:
    /// that reindex embeds and passes the file cap, so the whole tree gets
    /// vectors. The flag and the rebuild are of the one cell the operation
    /// read, with no other look at the cell between them. Turning it off
    /// bins the vector store, a write that can be long, and asks no
    /// rebuild.
    ///
    /// Refused with nothing written and no rebuild asked: an admit that is
    /// not this tenant's own for this operation, a gate that is closed or
    /// has left the admit's generation, before the cell is read or before
    /// the write, a cell that is held or empty in that generation, and a
    /// model that is not on disk.
    #[cfg(feature = "embeddings")]
    pub(crate) fn op_set_semantic(
        &self,
        admit: Admit<SetSemantic>,
    ) -> Result<WorkspaceReadView, SemanticRefused> {
        let Admitted {
            input: (),
            expected,
            source,
        } = admit.verify(self)?;
        let enabled = toggle_of(source, SEMANTIC_ENABLE, SEMANTIC_DISABLE)?;
        let (workspace, indexer, view) = self.with_cell_in(expected, |cell| {
            (
                Arc::clone(&cell.workspace),
                Arc::clone(&cell.indexer),
                self.view_in(cell, expected),
            )
        })?;
        if enabled {
            let model = workspace.semantic_model()?;
            if let Err(error) = self.model_on_disk(&model) {
                return Err(SemanticRefused::ModelNotDownloaded { model, error });
            }
        }
        self.open_before_write(expected)?;
        workspace.set_semantic_enabled(enabled)?;
        if enabled {
            indexer.request_rebuild();
        }
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            SetSemantic::ID,
            "semantic_enabled",
            enabled.to_string(),
        );
        Ok(view)
    }

    /// Store `model`, the admit's input, as the workspace's embedding model
    /// and answer the view of the cell it was stored in.
    ///
    /// Refused with nothing written: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the admit's
    /// generation, before the cell is read or before the write, and a cell
    /// that is held or empty in that generation.
    #[cfg(feature = "embeddings")]
    pub(crate) fn op_set_semantic_model(
        &self,
        admit: Admit<SetSemanticModel>,
    ) -> Result<WorkspaceReadView, AdminRefused> {
        let Admitted {
            input: model,
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        let (workspace, view) = self.with_cell_in(expected, |cell| {
            (Arc::clone(&cell.workspace), self.view_in(cell, expected))
        })?;
        self.open_before_write(expected)?;
        workspace.set_semantic_model(&model)?;
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            SetSemanticModel::ID,
            "semantic_model",
            model,
        );
        Ok(view)
    }

    /// Admit a fetch of the workspace's embedding model and answer the view
    /// of the cell as it is, which names the model. The operation writes
    /// nothing: the fetch is the route's, into the machine's model cache.
    ///
    /// Refused: an admit that is not this tenant's own for this operation,
    /// a gate that is closed or has left the admit's generation, and a
    /// cell that is held or empty in that generation.
    #[cfg(feature = "embeddings")]
    pub(crate) fn op_download_semantic_model(
        &self,
        admit: Admit<DownloadSemanticModel>,
    ) -> Result<WorkspaceReadView, OpRefused> {
        let Admitted {
            input: (),
            expected,
            #[cfg(test)]
            source,
            ..
        } = admit.verify(self)?;
        let view = self.with_cell_in(expected, |cell| self.view_in(cell, expected))?;
        #[cfg(test)]
        self.wrote(
            source,
            expected,
            DownloadSemanticModel::ID,
            "semantic_model",
            "download",
        );
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::Router;
    use chan_workspace::{RecoveryAction, ScreensaverTheme, Workspace, WorkspaceGeneration};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::super::super::endpoint::{
        DeleteScreensaverPin, PatchScreensaverState, PostIndexRebuild, PostPreflightDecision,
        PostReportsDisable, PostReportsEnable, PostScreensaverPin, PutExcludedDirs,
    };
    #[cfg(feature = "embeddings")]
    use super::super::super::endpoint::{
        PatchSemanticModel, PostSemanticDisable, PostSemanticDownload, PostSemanticEnable,
    };
    use super::super::super::witness::{Effect, EffectRecord, Step};
    use super::super::super::{PathGate, WorkspaceCell, WorkspaceCellLock};
    use super::super::row::SingleOp;
    use super::super::test_support::{issued, minted_admit};
    use super::super::{MintWitness, Nonce};
    use super::*;
    use crate::route_authority::{OpId, RouteEffect, TenantTable};
    use crate::routes::screensaver::PatchPayload;
    use crate::state::test_support::{make_test_state, workspace_app_state};
    use crate::state::AppState;

    const REBUILD: &str = "/api/index/rebuild";
    const SCREENSAVER: &str = "/api/screensaver/state";
    const PIN: &str = "/api/screensaver/pin";
    const EXCLUDED: &str = "/api/index/excluded-dirs";
    const DECISION: &str = "/api/preflight/decision";
    #[cfg(feature = "embeddings")]
    const SEMANTIC_MODEL: &str = "/api/index/semantic/model";
    #[cfg(feature = "embeddings")]
    const SEMANTIC_DOWNLOAD: &str = "/api/index/semantic/download";
    /// A model on offer that a fresh workspace does not name.
    #[cfg(feature = "embeddings")]
    const OTHER_MODEL: &str = "BAAI/bge-base-en-v1.5";

    /// A tenant over a real workspace with its indexer, as a served tenant
    /// holds them once its records are loaded: the gate is open.
    struct Tenant {
        _config: TempDir,
        _root: TempDir,
        workspace: Arc<Workspace>,
        state: Arc<AppState>,
    }

    fn tenant(settings_disabled: bool) -> Tenant {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library =
            chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        let state = Arc::new(AppState {
            settings_disabled,
            ..workspace_app_state(library, root.path().to_path_buf(), Arc::clone(&workspace))
        });
        Tenant {
            _config: config,
            _root: root,
            workspace,
            state,
        }
    }

    /// The newest generation the workspace's recovery was asked to reach,
    /// read once no pass is pending or running: a rebuild request raises it
    /// before the request is answered, and nothing else does in a workspace
    /// no file of which changes.
    async fn asked(workspace: &Workspace) -> WorkspaceGeneration {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !workspace.recovery_status().is_ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the workspace's recovery settles");
        workspace.recovery_status().generation
    }

    async fn post(router: &Router) -> Response {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(REBUILD)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    async fn json(response: Response) -> serde_json::Value {
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body");
        serde_json::from_slice(&body).expect("a JSON answer")
    }

    /// A real request through the tenant's own router: the rebuild is
    /// queued, the request's one effect record is written under its nonce
    /// and in the generation it was minted in, and no path is admitted.
    #[tokio::test]
    async fn a_rebuild_request_writes_its_one_effect_record_and_admits_no_path() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let issued = issued(&response);
        assert!(issued.ticket, "the row holds a ticket");
        assert_eq!(json(response).await, serde_json::json!({"queued": true}));

        let log = tenant.state.workspace.gate.test_witness();
        let record = EffectRecord {
            nonce: issued.nonce,
            generation: tenant.state.workspace.gate.test_generation(),
            effect: Effect::Admin {
                op: OpId::RequestRebuild,
                setting: "index",
                value: "rebuild".into(),
            },
        };
        assert_eq!(log.effects_of(issued.nonce), std::slice::from_ref(&record));
        assert_eq!(log.effects(), [record], "no effect of another request");
        assert_eq!(log.admissions(), [], "the operation admits no path");
        assert!(
            tenant.workspace.recovery_status().generation > before,
            "the rebuild was asked of the workspace's recovery"
        );
    }

    /// Two tenants in the same generation: an admit one minted, handed to
    /// the other's operation, is refused as an invariant broken, with no
    /// rebuild asked and no record written. No production path carries an
    /// admit across tenants; the test hands it over itself.
    #[tokio::test]
    async fn an_admit_minted_by_another_tenant_is_refused_with_nothing_done() {
        let ours = tenant(false);
        let theirs = tenant(false);
        assert_eq!(
            ours.state.workspace.gate.test_generation(),
            theirs.state.workspace.gate.test_generation()
        );
        let before = asked(&ours.workspace).await;
        let foreign = minted_admit::<PostIndexRebuild>(&theirs.state, REBUILD, ()).await;
        let refused = ours
            .state
            .workspace
            .op_request_rebuild(foreign)
            .expect_err("another tenant's admit");
        assert!(matches!(refused, OpRefused::Identity), "{refused:?}");
        let response = refused.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            json(response).await,
            serde_json::json!({"error": "operation identity mismatch"})
        );
        assert_eq!(ours.state.workspace.gate.test_witness().effects(), []);
        assert_eq!(theirs.state.workspace.gate.test_witness().effects(), []);
        assert_eq!(ours.workspace.recovery_status().generation, before);

        // The tenant's own admit, minted the same way, runs.
        let own = minted_admit::<PostIndexRebuild>(&ours.state, REBUILD, ()).await;
        ours.state
            .workspace
            .op_request_rebuild(own)
            .expect("the tenant's own admit");
        assert_eq!(ours.state.workspace.gate.test_witness().effects().len(), 1);
    }

    /// A gate that leaves the request's generation, or closes, between the
    /// mint and the operation's first look at it: the tenant's own router
    /// answers 503 `path_busy` with `Retry-After: 1`, asks no rebuild and
    /// writes no record.
    #[tokio::test]
    async fn a_gate_that_moved_on_after_the_mint_refuses_the_rebuild() {
        for (name, disturb) in [
            (
                "a new generation",
                (|gate: &PathGate| gate.test_advance_generation()) as fn(&PathGate),
            ),
            ("a closed gate", |gate: &PathGate| gate.test_close()),
        ] {
            let tenant = tenant(false);
            let before = asked(&tenant.workspace).await;
            let disturbed = Arc::new(AtomicUsize::new(0));
            tenant.state.workspace.gate.test_witness().on_step({
                let gate = Arc::downgrade(&tenant.state.workspace.gate);
                let disturbed = Arc::clone(&disturbed);
                move |step: Step| {
                    // After the mint, the row's extraction and the admit's
                    // verification, before the operation looks at the gate.
                    if step == Step::Verified {
                        disturb(&gate.upgrade().expect("the tenant's gate"));
                        disturbed.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
            let response = post(&crate::router(Arc::clone(&tenant.state))).await;
            assert_eq!(disturbed.load(Ordering::SeqCst), 1, "{name}");
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{name}");
            let issued = issued(&response);
            assert!(issued.ticket, "{name}: the request was minted");
            assert_eq!(json(response).await["code"], "path_busy", "{name}");
            let log = tenant.state.workspace.gate.test_witness();
            assert_eq!(log.effects(), [], "{name}");
            assert_eq!(log.admissions(), [], "{name}");
            assert_eq!(
                tenant.workspace.recovery_status().generation,
                before,
                "{name}: no rebuild was asked"
            );
        }
    }

    /// The settings guard sits outside the mint: a rebuild it refuses is
    /// issued nothing, asks nothing and records nothing.
    #[tokio::test]
    async fn a_rebuild_the_settings_guard_refuses_is_never_minted() {
        let tenant = tenant(true);
        let before = asked(&tenant.workspace).await;
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.extensions().get::<MintWitness>(), None);
        assert_eq!(tenant.state.workspace.gate.test_witness().effects(), []);
        assert_eq!(tenant.workspace.recovery_status().generation, before);
    }

    /// A tenant whose cell is empty answers as it did before the row held a
    /// ticket: the state's own refusal, with no record.
    #[tokio::test]
    async fn a_rebuild_on_an_empty_cell_answers_the_cells_refusal() {
        let state = make_test_state(false);
        let response = post(&crate::router(Arc::clone(&state))).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(issued(&response).ticket);
        assert_eq!(
            json(response).await,
            serde_json::json!({"error": "workspace cell missing outside a reset or import window"})
        );
        assert_eq!(state.workspace.gate.test_witness().effects(), []);
    }

    /// What a reset that is refused does to its tenant, as far as it goes
    /// without waiting: the cell's write guard, its first fence's close into
    /// a new generation, the workspace out of the cell and, the reset
    /// refused, back in it, and the gate open again. False where the cell is
    /// held, which a reset waits for.
    fn refused_reset(cell: &WorkspaceCellLock, gate: &PathGate) -> bool {
        let Ok(mut held) = cell.try_write() else {
            return false;
        };
        gate.test_close();
        gate.test_advance_generation();
        let workspace = held.take();
        *held = workspace;
        gate.enable();
        true
    }

    /// A reset that came between a rebuild's last check and its effect, and
    /// put the same workspace back, would leave the effect to reach that
    /// workspace from a request of the generation before. The operation
    /// holds the cell from its last check to the end of its effect, so the
    /// reset does not have the cell there, and the rebuild is queued in the
    /// generation it was minted in.
    #[tokio::test]
    async fn no_reset_comes_between_a_rebuilds_last_check_and_its_effect() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let generation = tenant.state.workspace.gate.test_generation();
        let reached = Arc::new(AtomicUsize::new(0));
        let reset = Arc::new(AtomicBool::new(false));
        tenant.state.workspace.gate.test_witness().on_step({
            let cell = Arc::clone(&tenant.state.workspace.cell);
            let gate = Arc::downgrade(&tenant.state.workspace.gate);
            let (reached, reset) = (Arc::clone(&reached), Arc::clone(&reset));
            move |step: Step| {
                if step == Step::Checked {
                    reached.fetch_add(1, Ordering::SeqCst);
                    let gate = gate.upgrade().expect("the tenant's gate");
                    if refused_reset(&cell, &gate) {
                        reset.store(true, Ordering::SeqCst);
                    }
                }
            }
        });
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert_eq!(
            reached.load(Ordering::SeqCst),
            1,
            "the operation came to its effect once"
        );
        let reset = reset.load(Ordering::SeqCst);
        let rebuilt = tenant.workspace.recovery_status().generation > before;
        let rebuilt_after_reset = reset && rebuilt;
        assert!(
            !rebuilt_after_reset,
            "a rebuild minted in the generation before reached the workspace a reset put back"
        );
        assert!(
            !reset,
            "a reset had the cell between the operation's last check and its effect"
        );
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let issued = issued(&response);
        assert_eq!(
            tenant.state.workspace.gate.test_witness().effects(),
            [EffectRecord {
                nonce: issued.nonce,
                generation,
                effect: Effect::Admin {
                    op: OpId::RequestRebuild,
                    setting: "index",
                    value: "rebuild".into(),
                },
            }]
        );
        assert_eq!(tenant.state.workspace.gate.test_generation(), generation);
        assert!(rebuilt, "the rebuild was asked in its own generation");
        // The operation is done, and a reset has the cell at once.
        assert!(refused_reset(
            &tenant.state.workspace.cell,
            &tenant.state.workspace.gate
        ));
    }

    /// A reset that ran whole between a rebuild's first look at the gate
    /// and its read of the cell, and put the same workspace back: the cell
    /// is free and filled, the gate is open, and only the gate's generation
    /// says the request is of the workspace's life before. The rebuild is
    /// refused, 503 `path_busy` with `Retry-After: 1`, and does not reach
    /// the workspace.
    #[tokio::test]
    async fn a_rebuild_minted_before_a_reset_that_put_the_workspace_back_is_refused() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let generation = tenant.state.workspace.gate.test_generation();
        let reset = Arc::new(AtomicBool::new(false));
        tenant.state.workspace.gate.test_witness().on_step({
            let cell = Arc::clone(&tenant.state.workspace.cell);
            let gate = Arc::downgrade(&tenant.state.workspace.gate);
            let reset = Arc::clone(&reset);
            move |step: Step| {
                if step == Step::Judged {
                    let gate = gate.upgrade().expect("the tenant's gate");
                    if refused_reset(&cell, &gate) {
                        reset.store(true, Ordering::SeqCst);
                    }
                }
            }
        });
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert!(
            reset.load(Ordering::SeqCst),
            "the reset ran after the operation's first look at the gate"
        );
        assert_eq!(
            tenant.state.workspace.gate.test_generation(),
            generation + 1
        );
        assert!(tenant.state.workspace.gate.test_open());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        assert!(issued(&response).ticket, "the request was minted");
        assert_eq!(json(response).await["code"], "path_busy");
        let log = tenant.state.workspace.gate.test_witness();
        assert_eq!(log.effects(), []);
        assert_eq!(log.admissions(), []);
        assert_eq!(
            tenant.workspace.recovery_status().generation,
            before,
            "no rebuild reached the workspace the reset put back"
        );
    }

    /// A request minted before a reset's first fence, whose operation looks
    /// at the cell once the reset holds it and has closed the gate into a
    /// new generation: its sample is stale, and it is told so, 503
    /// `path_busy` with `Retry-After: 1`, the held cell notwithstanding,
    /// whether the reset came before the operation's first look at the gate
    /// or between that look and its read of the cell. A request that meets
    /// the held cell in its own generation, before the reset's fence, is
    /// answered by the cell.
    #[tokio::test]
    async fn a_held_cell_never_hides_a_rebuilds_stale_generation() {
        for (at, fenced) in [
            (Step::Verified, true),
            (Step::Judged, true),
            (Step::Verified, false),
            (Step::Judged, false),
        ] {
            let name = format!("at {at:?}, fenced {fenced}");
            let tenant = tenant(false);
            let before = asked(&tenant.workspace).await;
            let held = Arc::new(Mutex::new(None));
            tenant.state.workspace.gate.test_witness().on_step({
                let cell = Arc::clone(&tenant.state.workspace.cell);
                let gate = Arc::downgrade(&tenant.state.workspace.gate);
                let held = Arc::clone(&held);
                move |step: Step| {
                    if step != at {
                        return;
                    }
                    // What a reset does first: the cell's write guard, then
                    // its first fence, which closes the gate into a new
                    // generation.
                    let guard = Arc::clone(&cell)
                        .try_write_owned()
                        .expect("the cell is free");
                    if fenced {
                        let gate = gate.upgrade().expect("the tenant's gate");
                        gate.test_close();
                        gate.test_advance_generation();
                    }
                    *held.lock().unwrap() = Some(guard);
                }
            });
            let response = post(&crate::router(Arc::clone(&tenant.state))).await;
            assert!(
                held.lock().unwrap().is_some(),
                "{name}: the reset took the cell after the mint"
            );
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{name}");
            assert!(issued(&response).ticket, "{name}: the request was minted");
            let answer = json(response).await;
            if fenced {
                assert_eq!(answer["code"], "path_busy", "{name}: a stale sample");
            } else {
                assert_eq!(
                    answer,
                    serde_json::json!({"error": crate::error::WORKSPACE_BUSY}),
                    "{name}: a held cell in the request's own generation"
                );
            }
            let log = tenant.state.workspace.gate.test_witness();
            assert_eq!(log.effects(), [], "{name}");
            assert_eq!(log.admissions(), [], "{name}");
            assert_eq!(
                tenant.workspace.recovery_status().generation,
                before,
                "{name}: no rebuild was asked"
            );
        }
    }

    /// One request through the tenant's own router, with `body` as its JSON
    /// where one is given.
    async fn send(state: &Arc<AppState>, method: &str, uri: &str, body: Option<&str>) -> Response {
        let request = Request::builder().method(method).uri(uri);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned())),
            None => request.body(Body::empty()),
        };
        crate::router(Arc::clone(state))
            .oneshot(request.expect("request"))
            .await
            .expect("infallible router")
    }

    /// What an operation answers an admit handed to it off its route: its
    /// refusal as the route answers it, or none where the operation ran.
    type Handed<'a> = Pin<Box<dyn Future<Output = Option<Response>> + 'a>>;

    /// Hand `op` of the tenant `runs` an admit of `E`'s row on `input`, as
    /// a real request to `uri` at the tenant `mints` yields it. No
    /// production path runs an operation off its route or carries an admit
    /// from one tenant to another; a test does both here.
    fn handed<'a, E, T, R>(
        runs: &'a Tenant,
        mints: &'a Tenant,
        uri: &'static str,
        input: <E::Op as TypedOp>::Input,
        op: fn(&TenantWorkspace, Admit<E::Op>) -> Result<T, R>,
    ) -> Handed<'a>
    where
        E: SingleOp,
        <E::Op as TypedOp>::Input: 'a,
        T: 'a,
        R: IntoResponse + 'a,
    {
        Box::pin(async move {
            let admit = minted_admit::<E>(&mints.state, uri, input).await;
            op(&runs.state.workspace, admit)
                .err()
                .map(IntoResponse::into_response)
        })
    }

    /// One settings row, as the tests of every row drive it.
    struct Case {
        name: &'static str,
        method: &'static str,
        uri: &'static str,
        body: Option<&'static str>,
        /// Whether the row sits behind the settings guard.
        guarded: bool,
        /// Leaves the tenant where the row's write changes what `reads`
        /// answers.
        arrange: fn(&Tenant),
        /// What the workspace reads of the setting the row writes.
        reads: fn(&Workspace) -> String,
        /// That reading once the row has written; none for a row that
        /// writes no setting.
        written: Option<&'static str>,
        /// Whether the row asks the indexer for a rebuild.
        rebuilds: bool,
        /// Whether the row's operation lets the cell go and judges the
        /// gate's life again before it writes.
        releases: bool,
        /// A JSON pointer into the row's answer and the value there.
        answer: (&'static str, serde_json::Value),
        /// The effect the operation records: its id, the setting and the
        /// value.
        effect: (OpId, &'static str, &'static str),
        /// The row's operation at the first tenant, on an admit the second
        /// tenant's own row minted for the request the case sends.
        handed: for<'a> fn(&'a Tenant, &'a Tenant) -> Handed<'a>,
    }

    /// The bytes `PIN_HASH` decodes to.
    const PIN_BYTES: [u8; 5] = [0xDE, 0xAD, 0xBE, 0xEF, 0x42];
    const PIN_HASH: &str = r#"{"hash":"3q2+70I="}"#;

    fn pin_reads(workspace: &Workspace) -> String {
        format!("{:?}", workspace.screensaver_pin_hash().expect("the hash"))
    }

    /// Every settings row a build without the `embeddings` feature has.
    fn base_cases() -> Vec<Case> {
        vec![
            Case {
                name: "reports enable",
                method: "POST",
                uri: REPORTS_ENABLE,
                body: None,
                guarded: true,
                arrange: |tenant| {
                    tenant
                        .workspace
                        .set_reports_enabled(false)
                        .expect("reports off")
                },
                reads: |workspace| workspace.reports_enabled().expect("the flag").to_string(),
                written: Some("true"),
                rebuilds: false,
                releases: true,
                answer: ("/enabled", serde_json::json!(true)),
                effect: (OpId::SetReports, "reports_enabled", "true"),
                handed: |runs, mints| {
                    handed::<PostReportsEnable, _, _>(
                        runs,
                        mints,
                        REPORTS_ENABLE,
                        (),
                        TenantWorkspace::op_set_reports,
                    )
                },
            },
            Case {
                name: "reports disable",
                method: "POST",
                uri: REPORTS_DISABLE,
                body: None,
                guarded: true,
                arrange: |_| {},
                reads: |workspace| workspace.reports_enabled().expect("the flag").to_string(),
                written: Some("false"),
                rebuilds: false,
                releases: true,
                answer: ("/enabled", serde_json::json!(false)),
                effect: (OpId::SetReports, "reports_enabled", "false"),
                handed: |runs, mints| {
                    handed::<PostReportsDisable, _, _>(
                        runs,
                        mints,
                        REPORTS_DISABLE,
                        (),
                        TenantWorkspace::op_set_reports,
                    )
                },
            },
            Case {
                name: "screensaver settings",
                method: "PATCH",
                uri: SCREENSAVER,
                body: Some(r#"{"enabled":true,"timeout_secs":60,"theme":"matrix"}"#),
                guarded: true,
                arrange: |_| {},
                reads: |workspace| {
                    let config = workspace
                        .dashboard_snapshot()
                        .expect("the dashboard config");
                    format!(
                        "{:?}",
                        (
                            config.screensaver_enabled,
                            config.screensaver_timeout_secs,
                            config.screensaver_theme
                        )
                    )
                },
                written: Some("(true, 60, Matrix)"),
                rebuilds: false,
                releases: true,
                answer: (
                    "",
                    serde_json::json!({"enabled": true, "timeout_secs": 60, "theme": "matrix", "pin_set": false}),
                ),
                effect: (
                    OpId::SetScreensaver,
                    "screensaver",
                    "enabled=Some(true) timeout_secs=Some(60) theme=Some(Matrix)",
                ),
                handed: |runs, mints| {
                    handed::<PatchScreensaverState, _, _>(
                        runs,
                        mints,
                        SCREENSAVER,
                        PatchPayload {
                            enabled: Some(true),
                            timeout_secs: Some(60),
                            theme: Some(ScreensaverTheme::Matrix),
                        },
                        TenantWorkspace::op_set_screensaver,
                    )
                },
            },
            Case {
                name: "pin set",
                method: "POST",
                uri: PIN,
                body: Some(PIN_HASH),
                guarded: true,
                arrange: |_| {},
                reads: pin_reads,
                written: Some("Some([222, 173, 190, 239, 66])"),
                rebuilds: false,
                releases: true,
                answer: ("/pin_set", serde_json::json!(true)),
                effect: (OpId::SetScreensaverPin, "screensaver_pin", "set"),
                handed: |runs, mints| {
                    handed::<PostScreensaverPin, _, _>(
                        runs,
                        mints,
                        PIN,
                        PIN_BYTES.to_vec(),
                        TenantWorkspace::op_set_screensaver_pin,
                    )
                },
            },
            Case {
                name: "pin clear",
                method: "DELETE",
                uri: PIN,
                body: None,
                guarded: true,
                arrange: |tenant| {
                    tenant
                        .workspace
                        .set_screensaver_pin_hash(Some(vec![1, 2, 3]))
                        .expect("a pin")
                },
                reads: pin_reads,
                written: Some("None"),
                rebuilds: false,
                releases: true,
                answer: ("/pin_set", serde_json::json!(false)),
                effect: (OpId::ClearScreensaverPin, "screensaver_pin", "cleared"),
                handed: |runs, mints| {
                    handed::<DeleteScreensaverPin, _, _>(
                        runs,
                        mints,
                        PIN,
                        (),
                        TenantWorkspace::op_clear_screensaver_pin,
                    )
                },
            },
            Case {
                name: "excluded directories",
                method: "PUT",
                uri: EXCLUDED,
                body: Some(r#"{"workspace":["Vendor"]}"#),
                guarded: false,
                arrange: |_| {},
                reads: |workspace| format!("{:?}", workspace.excluded_dirs().expect("the names")),
                written: Some(r#"["vendor"]"#),
                rebuilds: true,
                releases: true,
                answer: ("/workspace", serde_json::json!(["vendor"])),
                effect: (OpId::SetExcludedDirs, "excluded_dirs", r#"["vendor"]"#),
                handed: |runs, mints| {
                    handed::<PutExcludedDirs, _, _>(
                        runs,
                        mints,
                        EXCLUDED,
                        (vec!["Vendor".to_owned()], vec!["vendor".to_owned()]),
                        TenantWorkspace::op_set_excluded_dirs,
                    )
                },
            },
            Case {
                name: "boot decision: rebuild the index",
                method: "POST",
                uri: DECISION,
                body: Some(r#"{"step":"index","choice":"rebuild"}"#),
                guarded: false,
                arrange: |_| {},
                reads: |_| String::new(),
                written: None,
                rebuilds: true,
                releases: false,
                answer: ("/steps/0/id", serde_json::json!("index")),
                effect: (OpId::PreflightDecision, "index", "rebuild"),
                handed: |runs, mints| {
                    handed::<PostPreflightDecision, _, _>(
                        runs,
                        mints,
                        DECISION,
                        decision("index", "rebuild"),
                        TenantWorkspace::op_preflight_decision,
                    )
                },
            },
        ]
    }

    /// The row that turns semantic search on. Its operation writes only
    /// where the workspace's embedding model is on disk, which the case
    /// says of its tenant in place of the machine's model cache.
    #[cfg(feature = "embeddings")]
    fn semantic_enable_case() -> Case {
        Case {
            name: "semantic enable",
            method: "POST",
            uri: SEMANTIC_ENABLE,
            body: None,
            guarded: true,
            arrange: |tenant| {
                tenant
                    .state
                    .workspace
                    .gate
                    .test_witness()
                    .say_model_look(true)
            },
            reads: |workspace| workspace.semantic_enabled().expect("the flag").to_string(),
            written: Some("true"),
            rebuilds: true,
            releases: true,
            answer: ("/semantic_enabled", serde_json::json!(true)),
            effect: (OpId::SetSemantic, "semantic_enabled", "true"),
            handed: |runs, mints| {
                handed::<PostSemanticEnable, _, _>(
                    runs,
                    mints,
                    SEMANTIC_ENABLE,
                    (),
                    TenantWorkspace::op_set_semantic,
                )
            },
        }
    }

    /// The settings rows that exist only with the `embeddings` feature, but
    /// for those whose route fetches the embedding model from the network,
    /// which no test sends.
    #[cfg(feature = "embeddings")]
    fn embeddings_cases() -> Vec<Case> {
        vec![
            semantic_enable_case(),
            Case {
                name: "boot decision: skip the model",
                method: "POST",
                uri: DECISION,
                body: Some(r#"{"step":"model","choice":"skip"}"#),
                guarded: false,
                arrange: |tenant| {
                    tenant
                        .workspace
                        .set_semantic_enabled(true)
                        .expect("semantic on")
                },
                reads: |workspace| workspace.semantic_enabled().expect("the flag").to_string(),
                written: Some("false"),
                rebuilds: false,
                releases: true,
                answer: ("/steps/0/id", serde_json::json!("index")),
                effect: (OpId::PreflightDecision, "model", "skip"),
                handed: |runs, mints| {
                    handed::<PostPreflightDecision, _, _>(
                        runs,
                        mints,
                        DECISION,
                        decision("model", "skip"),
                        TenantWorkspace::op_preflight_decision,
                    )
                },
            },
            Case {
                name: "semantic disable",
                method: "POST",
                uri: SEMANTIC_DISABLE,
                body: None,
                guarded: true,
                arrange: |tenant| {
                    tenant
                        .workspace
                        .set_semantic_enabled(true)
                        .expect("semantic on")
                },
                reads: |workspace| workspace.semantic_enabled().expect("the flag").to_string(),
                written: Some("false"),
                rebuilds: false,
                releases: true,
                answer: ("/semantic_enabled", serde_json::json!(false)),
                effect: (OpId::SetSemantic, "semantic_enabled", "false"),
                handed: |runs, mints| {
                    handed::<PostSemanticDisable, _, _>(
                        runs,
                        mints,
                        SEMANTIC_DISABLE,
                        (),
                        TenantWorkspace::op_set_semantic,
                    )
                },
            },
            Case {
                name: "semantic model",
                method: "PATCH",
                uri: SEMANTIC_MODEL,
                body: Some(r#"{"model":"BAAI/bge-base-en-v1.5"}"#),
                guarded: true,
                arrange: |_| {},
                reads: |workspace| workspace.semantic_model().expect("the model"),
                written: Some(OTHER_MODEL),
                rebuilds: false,
                releases: true,
                answer: ("/model_name", serde_json::json!(OTHER_MODEL)),
                effect: (OpId::SetSemanticModel, "semantic_model", OTHER_MODEL),
                handed: |runs, mints| {
                    handed::<PatchSemanticModel, _, _>(
                        runs,
                        mints,
                        SEMANTIC_MODEL,
                        OTHER_MODEL.to_owned(),
                        TenantWorkspace::op_set_semantic_model,
                    )
                },
            },
        ]
    }

    /// Every settings row a test can send.
    fn cases() -> Vec<Case> {
        #[cfg(not(feature = "embeddings"))]
        let with_embeddings = Vec::new();
        #[cfg(feature = "embeddings")]
        let with_embeddings = embeddings_cases();
        base_cases().into_iter().chain(with_embeddings).collect()
    }

    fn decision(step: &str, choice: &str) -> DecisionBody {
        DecisionBody {
            step: step.to_owned(),
            choice: choice.to_owned(),
        }
    }

    /// What a request that is refused leaves as it found it: the setting
    /// its row writes, as the workspace reads it, and the generation the
    /// workspace's recovery was asked to reach, which a rebuild raises.
    /// Taken once the recovery has settled.
    async fn standing(tenant: &Tenant, case: &Case) -> (String, WorkspaceGeneration) {
        let generation = asked(&tenant.workspace).await;
        ((case.reads)(&tenant.workspace), generation)
    }

    /// The same two readings as they are now.
    fn stands(tenant: &Tenant, case: &Case) -> (String, WorkspaceGeneration) {
        (
            (case.reads)(&tenant.workspace),
            tenant.workspace.recovery_status().generation,
        )
    }

    fn advance(gate: &PathGate) {
        gate.test_advance_generation();
    }

    fn close(gate: &PathGate) {
        gate.test_close();
    }

    /// One way a test moves a gate on under a request it has minted, with
    /// its name.
    type Disturbance = (&'static str, fn(&PathGate));

    const DISTURBANCES: [Disturbance; 2] =
        [("a new generation", advance), ("a closed gate", close)];

    /// Run `disturb` on the tenant's gate each time one of its operations
    /// is at `at`, and count the times.
    fn disturb_at(tenant: &Tenant, at: Step, disturb: fn(&PathGate)) -> Arc<AtomicUsize> {
        let disturbed = Arc::new(AtomicUsize::new(0));
        tenant.state.workspace.gate.test_witness().on_step({
            let gate = Arc::downgrade(&tenant.state.workspace.gate);
            let disturbed = Arc::clone(&disturbed);
            move |step: Step| {
                if step == at {
                    disturb(&gate.upgrade().expect("the tenant's gate"));
                    disturbed.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        disturbed
    }

    /// The cell's write guard, once a test's hook has taken it.
    type HeldCell = Arc<Mutex<Option<tokio::sync::OwnedRwLockWriteGuard<Option<WorkspaceCell>>>>>;

    /// Take the cell's write guard the first time one of the tenant's
    /// operations is at `at`, as a reset does first, and keep it until the
    /// test lets it go. With `fenced` the hold goes on as a reset does: its
    /// first fence closes the gate into a new generation.
    fn hold_cell_at(tenant: &Tenant, at: Step, fenced: bool) -> HeldCell {
        let held: HeldCell = Arc::new(Mutex::new(None));
        tenant.state.workspace.gate.test_witness().on_step({
            let cell = Arc::clone(&tenant.state.workspace.cell);
            let gate = Arc::downgrade(&tenant.state.workspace.gate);
            let held = Arc::clone(&held);
            move |step: Step| {
                if step != at || held.lock().unwrap().is_some() {
                    return;
                }
                let guard = Arc::clone(&cell)
                    .try_write_owned()
                    .expect("the cell is free");
                if fenced {
                    let gate = gate.upgrade().expect("the tenant's gate");
                    gate.test_close();
                    gate.test_advance_generation();
                }
                *held.lock().unwrap() = Some(guard);
            }
        });
        held
    }

    /// `response` answers a request whose gate moved on after its mint: 503
    /// `path_busy` with `Retry-After: 1`, and no record at the tenant's
    /// gate.
    async fn assert_path_busy(tenant: &Tenant, response: Response, name: &str) {
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
        assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{name}");
        assert!(issued(&response).ticket, "{name}: the request was minted");
        assert_eq!(json(response).await["code"], "path_busy", "{name}");
        let log = tenant.state.workspace.gate.test_witness();
        assert_eq!(log.effects(), [], "{name}");
        assert_eq!(log.admissions(), [], "{name}");
    }

    /// A real request to each settings row through the tenant's own router:
    /// the row's answer, the setting as the workspace then reads it, a
    /// ticket issued, the operation's one effect record under the request's
    /// nonce and in the generation it was minted in, and no path admitted.
    #[tokio::test]
    async fn a_settings_request_writes_its_one_effect_record_and_admits_no_path() {
        for case in cases() {
            let name = case.name;
            let tenant = tenant(false);
            (case.arrange)(&tenant);
            let (before, asked_before) = standing(&tenant, &case).await;
            assert_ne!(
                Some(before.as_str()),
                case.written,
                "{name}: fixture: the workspace already reads what the row writes"
            );
            let response = send(&tenant.state, case.method, case.uri, case.body).await;
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            let issued = issued(&response);
            assert!(issued.ticket, "{name}: the row holds a ticket");
            let answer = json(response).await;
            assert_eq!(
                answer.pointer(case.answer.0),
                Some(&case.answer.1),
                "{name}: {answer}"
            );

            let log = tenant.state.workspace.gate.test_witness();
            let (op, setting, value) = case.effect;
            let record = EffectRecord {
                nonce: issued.nonce,
                generation: tenant.state.workspace.gate.test_generation(),
                effect: Effect::Admin {
                    op,
                    setting,
                    value: value.into(),
                },
            };
            assert_eq!(
                log.effects_of(issued.nonce),
                std::slice::from_ref(&record),
                "{name}"
            );
            assert_eq!(
                log.effects(),
                [record],
                "{name}: no effect of another request"
            );
            assert_eq!(log.admissions(), [], "{name}: the operation admits no path");
            if let Some(written) = case.written {
                assert_eq!(
                    (case.reads)(&tenant.workspace),
                    written,
                    "{name}: the setting as the workspace reads it"
                );
            }
            if case.rebuilds {
                assert!(
                    tenant.workspace.recovery_status().generation > asked_before,
                    "{name}: the rebuild was asked of the workspace's recovery"
                );
            }
        }
    }

    /// The states of the code report an indexer has announced on `events`
    /// so far.
    fn report_states(events: &mut tokio::sync::broadcast::Receiver<String>) -> Vec<String> {
        let mut states = Vec::new();
        while let Ok(event) = events.try_recv() {
            let event: serde_json::Value = serde_json::from_str(&event).expect("a JSON event");
            if event["type"] == "report_state" {
                states.push(event["state"].as_str().expect("a state").to_owned());
            }
        }
        states
    }

    /// The two rows that run the reports toggle write each its own value:
    /// the flag the workspace keeps, the row's answer, and what the indexer
    /// of the same cell is told, which it announces.
    #[tokio::test]
    async fn the_two_reports_rows_write_their_own_value() {
        let tenant = tenant(false);
        assert!(
            tenant.workspace.reports_enabled().expect("the flag"),
            "fixture: reports start on"
        );
        let mut events = tenant.state.events_tx.subscribe();
        for (uri, enabled, announced) in [
            (REPORTS_DISABLE, false, "disabled"),
            (REPORTS_ENABLE, true, "idle"),
        ] {
            let response = send(&tenant.state, "POST", uri, None).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                json(response).await,
                serde_json::json!({"enabled": enabled}),
                "{uri}"
            );
            assert_eq!(
                tenant.workspace.reports_enabled().expect("the flag"),
                enabled,
                "{uri}: the flag the workspace keeps"
            );
            assert_eq!(
                report_states(&mut events),
                [announced],
                "{uri}: what the cell's indexer was told"
            );
        }
    }

    /// The source of an admit a request to `verb` on `path` of the
    /// workspace's table would be minted with.
    fn source_of(verb: Verb, path: &'static str) -> Source {
        Source::Http {
            table: TenantTable::Workspace,
            row: RowKey { verb, path },
            branch: None,
            nonce: Nonce::draw(),
        }
    }

    /// The toggles two rows share, each with its row for on and for off.
    fn toggles() -> Vec<(OpId, &'static str, &'static str)> {
        #[cfg(not(feature = "embeddings"))]
        let semantic = None;
        #[cfg(feature = "embeddings")]
        let semantic = Some((OpId::SetSemantic, SEMANTIC_ENABLE, SEMANTIC_DISABLE));
        std::iter::once((OpId::SetReports, REPORTS_ENABLE, REPORTS_DISABLE))
            .chain(semantic)
            .collect()
    }

    /// Every row of the workspace's table that runs a toggle two rows share
    /// has a value, the rows of one toggle have both values between them,
    /// and a row the table gives another operation, or the same path under
    /// another verb, has none.
    #[test]
    fn every_row_that_runs_a_shared_toggle_has_a_value() {
        for (op, on, off) in toggles() {
            let mut values = Vec::new();
            for &(verb, path, _, effect) in TenantTable::Workspace.rows() {
                if effect != RouteEffect::Gated(op) {
                    continue;
                }
                match toggle_of(source_of(verb, path), on, off) {
                    Ok(value) => values.push((path, value)),
                    Err(refused) => panic!("{op:?}: {verb:?} {path} has no value: {refused:?}"),
                }
            }
            assert_eq!(
                values,
                [(on, true), (off, false)],
                "{op:?}: the rows that run it, in the table's order, each with its value"
            );
            for (verb, path) in [(Verb::Post, REBUILD), (Verb::Put, on), (Verb::Delete, off)] {
                let refused = toggle_of(source_of(verb, path), on, off);
                assert!(
                    matches!(refused, Err(OpRefused::Identity)),
                    "{op:?}: {verb:?} {path}: {refused:?}"
                );
            }
        }
    }

    /// The settings guard sits outside the mint: a settings write it
    /// refuses is issued nothing, writes nothing and records nothing.
    #[tokio::test]
    async fn a_settings_write_the_guard_refuses_is_never_minted() {
        let guarded: Vec<Case> = cases().into_iter().filter(|case| case.guarded).collect();
        assert!(guarded.len() >= 5, "the rows of the settings lane");
        for case in guarded {
            let name = case.name;
            let tenant = tenant(true);
            (case.arrange)(&tenant);
            let before = standing(&tenant, &case).await;
            let response = send(&tenant.state, case.method, case.uri, case.body).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name}");
            assert_eq!(response.extensions().get::<MintWitness>(), None, "{name}");
            assert_eq!(
                tenant.state.workspace.gate.test_witness().effects(),
                [],
                "{name}"
            );
            assert_eq!(stands(&tenant, &case), before, "{name}");
        }
    }

    /// Two tenants in the same generation: an admit one minted, handed to
    /// the other's operation of `case`'s row, is refused as an invariant
    /// broken, 500, with the setting as it was, no rebuild asked and no
    /// record at either gate.
    async fn assert_another_tenants_admit_is_refused(case: &Case) {
        let name = case.name;
        let (ours, theirs) = (tenant(false), tenant(false));
        assert_eq!(
            ours.state.workspace.gate.test_generation(),
            theirs.state.workspace.gate.test_generation(),
            "{name}"
        );
        (case.arrange)(&ours);
        let before = standing(&ours, case).await;
        let Some(refused) = (case.handed)(&ours, &theirs).await else {
            panic!("{name}: another tenant's admit ran");
        };
        assert_eq!(
            refused.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{name}"
        );
        assert_eq!(
            json(refused).await,
            serde_json::json!({"error": "operation identity mismatch"}),
            "{name}"
        );
        assert_eq!(
            ours.state.workspace.gate.test_witness().effects(),
            [],
            "{name}"
        );
        assert_eq!(
            theirs.state.workspace.gate.test_witness().effects(),
            [],
            "{name}"
        );
        assert_eq!(stands(&ours, case), before, "{name}");
    }

    /// An admit another tenant minted changes no setting, whatever the row.
    /// The tenant's own admit, minted the same way and handed to the same
    /// operation, runs: it writes the setting and its one record.
    #[tokio::test]
    async fn an_admit_minted_by_another_tenant_changes_no_setting() {
        for case in cases() {
            let name = case.name;
            assert_another_tenants_admit_is_refused(&case).await;

            let ours = tenant(false);
            (case.arrange)(&ours);
            let own = (case.handed)(&ours, &ours).await;
            assert!(
                own.is_none(),
                "{name}: the tenant's own admit was refused: {:?}",
                own.map(|refused| refused.status())
            );
            assert_eq!(
                ours.state.workspace.gate.test_witness().effects().len(),
                1,
                "{name}"
            );
            if let Some(written) = case.written {
                assert_eq!((case.reads)(&ours.workspace), written, "{name}");
            }
        }
    }

    /// A gate that leaves the request's generation, or closes, between the
    /// mint and the operation's first look at it: `case`'s row answers 503
    /// `path_busy` with `Retry-After: 1`, writes nothing, asks no rebuild
    /// and writes no record.
    async fn assert_refused_once_the_gate_moved_on(case: &Case) {
        for (moved, disturb) in DISTURBANCES {
            let name = format!("{}, {moved}", case.name);
            let tenant = tenant(false);
            (case.arrange)(&tenant);
            let before = standing(&tenant, case).await;
            // After the mint, the row's extraction and the admit's
            // verification, before the operation looks at the gate.
            let disturbed = disturb_at(&tenant, Step::Verified, disturb);
            let response = send(&tenant.state, case.method, case.uri, case.body).await;
            assert_eq!(disturbed.load(Ordering::SeqCst), 1, "{name}");
            assert_path_busy(&tenant, response, &name).await;
            assert_eq!(stands(&tenant, case), before, "{name}");
        }
    }

    /// A gate that moved on after the mint changes no setting, whatever the
    /// row.
    #[tokio::test]
    async fn a_gate_that_moved_on_after_the_mint_changes_no_setting() {
        for case in cases() {
            assert_refused_once_the_gate_moved_on(&case).await;
        }
    }

    /// A request minted before a reset's first fence, whose operation looks
    /// at the cell once the reset holds it and has closed the gate into a
    /// new generation: `case`'s row is told its sample is stale, 503
    /// `path_busy` with `Retry-After: 1`, the held cell notwithstanding,
    /// whether the reset came before the operation's first look at the gate
    /// or between that look and its read of the cell. A request that meets
    /// the held cell in its own generation is answered by the cell. Neither
    /// writes, asks a rebuild or records.
    async fn assert_a_held_cell_hides_no_stale_generation(case: &Case) {
        for (at, fenced) in [
            (Step::Verified, true),
            (Step::Judged, true),
            (Step::Verified, false),
            (Step::Judged, false),
        ] {
            let name = format!("{}, at {at:?}, fenced {fenced}", case.name);
            let tenant = tenant(false);
            (case.arrange)(&tenant);
            let before = standing(&tenant, case).await;
            let held = hold_cell_at(&tenant, at, fenced);
            let response = send(&tenant.state, case.method, case.uri, case.body).await;
            assert!(
                held.lock().unwrap().is_some(),
                "{name}: the reset took the cell after the mint"
            );
            if fenced {
                assert_path_busy(&tenant, response, &name).await;
            } else {
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
                assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{name}");
                assert!(issued(&response).ticket, "{name}: the request was minted");
                assert_eq!(
                    json(response).await,
                    serde_json::json!({"error": crate::error::WORKSPACE_BUSY}),
                    "{name}: a held cell in the request's own generation"
                );
                let log = tenant.state.workspace.gate.test_witness();
                assert_eq!(log.effects(), [], "{name}");
                assert_eq!(log.admissions(), [], "{name}");
            }
            assert_eq!(stands(&tenant, case), before, "{name}");
        }
    }

    /// A held cell never hides a stale generation from a settings write,
    /// whatever the row.
    #[tokio::test]
    async fn a_held_cell_never_hides_a_settings_writes_stale_generation() {
        for case in cases() {
            assert_a_held_cell_hides_no_stale_generation(&case).await;
        }
    }

    /// A gate that leaves the request's generation, or closes, once the
    /// operation has read the cell and let it go, before its write: each
    /// row whose operation writes with the cell let go answers 503
    /// `path_busy` with `Retry-After: 1`, writes nothing, asks no rebuild
    /// and writes no record.
    #[tokio::test]
    async fn a_gate_that_moved_between_the_cell_and_the_write_changes_no_setting() {
        let releasing: Vec<Case> = cases().into_iter().filter(|case| case.releases).collect();
        assert!(releasing.len() >= 6, "the rows that write to the disk");
        for case in releasing {
            for (moved, disturb) in DISTURBANCES {
                let name = format!("{}, {moved}", case.name);
                let tenant = tenant(false);
                (case.arrange)(&tenant);
                let before = standing(&tenant, &case).await;
                let disturbed = disturb_at(&tenant, Step::Released, disturb);
                let response = send(&tenant.state, case.method, case.uri, case.body).await;
                assert_eq!(
                    disturbed.load(Ordering::SeqCst),
                    1,
                    "{name}: the operation came to its write once"
                );
                assert_path_busy(&tenant, response, &name).await;
                assert_eq!(stands(&tenant, &case), before, "{name}");
            }
        }
    }

    /// `view` is what an operation handed back with the cell held from the
    /// moment the operation let it go: it pins the workspace the operation
    /// wrote and, once the hold ends, is the cell's own in the generation
    /// the operation ran in.
    fn assert_view_of_the_held_cell(
        tenant: &Tenant,
        held: &HeldCell,
        view: &WorkspaceReadView,
        name: &str,
    ) {
        assert!(
            held.lock().unwrap().is_some(),
            "{name}: the hold took the cell once the operation let it go"
        );
        assert!(
            view.test_same_workspace(&tenant.workspace),
            "{name}: the view pins the workspace the operation wrote"
        );
        assert!(
            view.still_current().is_err(),
            "{name}: fixture: the cell is held"
        );
        *held.lock().unwrap() = None;
        assert!(
            view.still_current().is_ok(),
            "{name}: the view is of the cell and the generation the operation wrote in"
        );
    }

    /// An operation that hands back a view reads the cell once: with the
    /// cell held from the moment the operation let it go, by a hold that
    /// begins no generation, it writes through the workspace it took and
    /// hands back the view it made of that cell. An operation that looked
    /// at the cell again for its answer would be told the cell is busy,
    /// with its setting written.
    #[tokio::test]
    async fn the_view_a_settings_operation_hands_back_is_of_the_cell_it_wrote() {
        let tenant = tenant(false);
        let held = hold_cell_at(&tenant, Step::Released, false);
        let admit = minted_admit::<PostScreensaverPin>(&tenant.state, PIN, vec![7]).await;
        let view = tenant
            .state
            .workspace
            .op_set_screensaver_pin(admit)
            .expect("the hash is stored");
        assert_eq!(pin_reads(&tenant.workspace), "Some([7])");
        assert_view_of_the_held_cell(&tenant, &held, &view, "pin set");

        let held = hold_cell_at(&tenant, Step::Released, false);
        let admit = minted_admit::<DeleteScreensaverPin>(&tenant.state, PIN, ()).await;
        let view = tenant
            .state
            .workspace
            .op_clear_screensaver_pin(admit)
            .expect("the hash is cleared");
        assert_eq!(pin_reads(&tenant.workspace), "None");
        assert_view_of_the_held_cell(&tenant, &held, &view, "pin clear");

        // The rebuild a boot decision asks runs under the read of the
        // cell, and the view it hands back is made there.
        let admit = minted_admit::<PostPreflightDecision>(
            &tenant.state,
            DECISION,
            decision("index", "rebuild"),
        )
        .await;
        let decided = tenant
            .state
            .workspace
            .op_preflight_decision(admit)
            .expect("the rebuild is asked");
        assert!(decided.view().test_same_workspace(&tenant.workspace));
        assert!(decided.view().still_current().is_ok());
    }

    /// The names an excluded-directories request stores and the rebuild it
    /// asks are of the one cell its operation read. With the cell held from
    /// the moment the operation let it go, by a hold that begins no
    /// generation, the names are stored, the rebuild is asked of the
    /// indexer the operation took with the workspace, and the view handed
    /// back is of that cell. A rebuild asked through another look at the
    /// cell would be skipped behind the hold, with the names stored.
    ///
    /// The operation runs on the test's own thread and the workspace's
    /// recovery is read before the test yields, so the pass it finds
    /// pending is the one the operation left: the reconcile the stored
    /// names ask for, raised to a full rebuild by the indexer.
    #[tokio::test]
    async fn the_names_and_their_rebuild_are_of_the_one_cell_the_operation_read() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let admit = minted_admit::<PutExcludedDirs>(
            &tenant.state,
            EXCLUDED,
            (vec!["Vendor".to_owned()], vec!["vendor".to_owned()]),
        )
        .await;
        let held = hold_cell_at(&tenant, Step::Released, false);
        let view = tenant
            .state
            .workspace
            .op_set_excluded_dirs(admit)
            .expect("the names are stored");
        let recovery = tenant.workspace.recovery_status();
        assert_eq!(
            tenant.workspace.excluded_dirs().expect("the names"),
            ["vendor"]
        );
        assert!(recovery.generation > before, "{recovery:?}");
        assert_eq!(
            recovery.pending.map(|pass| pass.action),
            Some(RecoveryAction::FullRebuild),
            "the rebuild was asked of the indexer of the cell the names were stored in: \
             {recovery:?}"
        );
        assert_view_of_the_held_cell(&tenant, &held, &view, "excluded directories");
    }

    /// A reset that came between a decided rebuild's last check and its
    /// effect, and put the same workspace back, would leave the effect to
    /// reach that workspace from a request of the generation before. The
    /// operation holds the cell from its last check to the end of its
    /// effect, so the reset does not have the cell there.
    #[tokio::test]
    async fn no_reset_comes_between_a_decided_rebuilds_last_check_and_its_effect() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let generation = tenant.state.workspace.gate.test_generation();
        let reached = Arc::new(AtomicUsize::new(0));
        let reset = Arc::new(AtomicBool::new(false));
        tenant.state.workspace.gate.test_witness().on_step({
            let cell = Arc::clone(&tenant.state.workspace.cell);
            let gate = Arc::downgrade(&tenant.state.workspace.gate);
            let (reached, reset) = (Arc::clone(&reached), Arc::clone(&reset));
            move |step: Step| {
                if step == Step::Checked {
                    reached.fetch_add(1, Ordering::SeqCst);
                    let gate = gate.upgrade().expect("the tenant's gate");
                    if refused_reset(&cell, &gate) {
                        reset.store(true, Ordering::SeqCst);
                    }
                }
            }
        });
        let body = r#"{"step":"index","choice":"rebuild"}"#;
        let response = send(&tenant.state, "POST", DECISION, Some(body)).await;
        assert_eq!(
            reached.load(Ordering::SeqCst),
            1,
            "the operation came to its effect once"
        );
        assert!(
            !reset.load(Ordering::SeqCst),
            "a reset had the cell between the operation's last check and its effect"
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(tenant.state.workspace.gate.test_generation(), generation);
        assert_eq!(
            tenant.state.workspace.gate.test_witness().effects().len(),
            1
        );
        assert!(
            tenant.workspace.recovery_status().generation > before,
            "the rebuild was asked in its own generation"
        );
        // The operation is done, and a reset has the cell at once.
        assert!(refused_reset(
            &tenant.state.workspace.cell,
            &tenant.state.workspace.gate
        ));
    }

    /// The refusals of an operation no test sends a request for, because
    /// its route goes on to fetch the embedding model from the network.
    /// `hand` runs the operation at the first tenant on an admit the second
    /// minted. Another tenant's admit is refused as an invariant broken.
    /// The tenant's own is refused as busy once its gate moved on after
    /// the mint, also behind a cell a reset holds and has fenced, and by
    /// the cell where the hold began no generation. None leaves a record.
    #[cfg(feature = "embeddings")]
    async fn assert_refusals_off_the_route(
        row: &str,
        hand: for<'a> fn(&'a Tenant, &'a Tenant) -> Handed<'a>,
    ) {
        let (ours, theirs) = (tenant(false), tenant(false));
        let refused = hand(&ours, &theirs)
            .await
            .expect("another tenant's admit ran");
        assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR, "{row}");
        assert_eq!(
            json(refused).await,
            serde_json::json!({"error": "operation identity mismatch"}),
            "{row}"
        );
        assert_eq!(
            ours.state.workspace.gate.test_witness().effects(),
            [],
            "{row}"
        );
        assert_eq!(
            theirs.state.workspace.gate.test_witness().effects(),
            [],
            "{row}"
        );

        for (moved, disturb) in DISTURBANCES {
            let name = format!("{row}, {moved}");
            let tenant = tenant(false);
            let disturbed = disturb_at(&tenant, Step::Verified, disturb);
            let refused = hand(&tenant, &tenant)
                .await
                .expect("an admit of a gate that moved on ran");
            assert_eq!(disturbed.load(Ordering::SeqCst), 1, "{name}");
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(refused.headers()[header::RETRY_AFTER], "1", "{name}");
            assert_eq!(json(refused).await["code"], "path_busy", "{name}");
            assert_eq!(
                tenant.state.workspace.gate.test_witness().effects(),
                [],
                "{name}"
            );
        }

        for (at, fenced) in [
            (Step::Verified, true),
            (Step::Judged, true),
            (Step::Verified, false),
            (Step::Judged, false),
        ] {
            let name = format!("{row}, at {at:?}, fenced {fenced}");
            let tenant = tenant(false);
            let held = hold_cell_at(&tenant, at, fenced);
            let refused = hand(&tenant, &tenant)
                .await
                .expect("an admit ran behind a held cell");
            assert!(
                held.lock().unwrap().is_some(),
                "{name}: the reset took the cell after the mint"
            );
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(refused.headers()[header::RETRY_AFTER], "1", "{name}");
            let answer = json(refused).await;
            if fenced {
                assert_eq!(answer["code"], "path_busy", "{name}: a stale sample");
            } else {
                assert_eq!(
                    answer,
                    serde_json::json!({"error": crate::error::WORKSPACE_BUSY}),
                    "{name}: a held cell in the request's own generation"
                );
            }
            assert_eq!(
                tenant.state.workspace.gate.test_witness().effects(),
                [],
                "{name}"
            );
        }
    }

    #[cfg(feature = "embeddings")]
    fn hand_decided_download<'a>(runs: &'a Tenant, mints: &'a Tenant) -> Handed<'a> {
        handed::<PostPreflightDecision, _, _>(
            runs,
            mints,
            DECISION,
            decision("model", "download"),
            TenantWorkspace::op_preflight_decision,
        )
    }

    /// A boot decision to download the embedding model is admitted in the
    /// generation its request was minted in and writes nothing: the
    /// operation says the model is the route's to fetch, hands back a view
    /// of the cell as it is, and records the admission. The fetch reaches
    /// the network, so no test sends the request: the operation is handed
    /// an admit the row's own mint and extractor made, and the row's
    /// handler does not run.
    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn a_decided_model_download_is_admitted_and_left_to_its_route() {
        let tenant = tenant(false);
        tenant
            .workspace
            .set_semantic_enabled(true)
            .expect("semantic on");
        let before = asked(&tenant.workspace).await;
        let admit = minted_admit::<PostPreflightDecision>(
            &tenant.state,
            DECISION,
            decision("model", "download"),
        )
        .await;
        let decided = tenant
            .state
            .workspace
            .op_preflight_decision(admit)
            .expect("the download is admitted");
        assert!(decided.fetches_model(), "the fetch is left to the route");
        assert!(decided.view().test_same_workspace(&tenant.workspace));
        assert!(decided.view().still_current().is_ok());
        let effects = tenant.state.workspace.gate.test_witness().effects();
        let [record] = effects.as_slice() else {
            panic!("one record of the admission: {effects:?}");
        };
        assert_eq!(
            (record.generation, &record.effect),
            (
                tenant.state.workspace.gate.test_generation(),
                &Effect::Admin {
                    op: OpId::PreflightDecision,
                    setting: "model",
                    value: "download".into(),
                }
            )
        );
        assert!(
            tenant.workspace.semantic_enabled().expect("the flag"),
            "the workspace's semantic flag stays on"
        );
        assert_eq!(tenant.workspace.recovery_status().generation, before);

        assert_refusals_off_the_route("boot decision: download the model", hand_decided_download)
            .await;
    }

    /// The decisions nothing offers, each with the words that refuse it.
    fn decisions_not_offered() -> Vec<(&'static str, &'static str)> {
        let mut refused = vec![
            (
                r#"{"step":"theme","choice":"dark"}"#,
                r#"no pending pre-flight decision for step "theme""#,
            ),
            (
                r#"{"step":"index","choice":"wait"}"#,
                r#"unknown choice "wait" for pre-flight step "index""#,
            ),
        ];
        #[cfg(feature = "embeddings")]
        refused.push((
            r#"{"step":"model","choice":"later"}"#,
            r#"unknown choice "later" for pre-flight step "model""#,
        ));
        #[cfg(not(feature = "embeddings"))]
        refused.push((
            r#"{"step":"model","choice":"skip"}"#,
            r#"no pending pre-flight decision for step "model""#,
        ));
        refused
    }

    /// A decision for a step with nothing to decide, and a choice its step
    /// does not offer, are refused by the operation: 400 naming the step
    /// or the choice, for a request that was minted, with nothing asked of
    /// the workspace and no record.
    #[tokio::test]
    async fn a_decision_nothing_offers_is_refused_with_nothing_applied() {
        for (body, words) in decisions_not_offered() {
            let tenant = tenant(false);
            let before = asked(&tenant.workspace).await;
            let response = send(&tenant.state, "POST", DECISION, Some(body)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            assert!(issued(&response).ticket, "{body}: the request was minted");
            assert_eq!(
                json(response).await,
                serde_json::json!({"error": words}),
                "{body}"
            );
            let log = tenant.state.workspace.gate.test_witness();
            assert_eq!(log.effects(), [], "{body}");
            assert_eq!(log.admissions(), [], "{body}");
            assert_eq!(
                tenant.workspace.recovery_status().generation,
                before,
                "{body}"
            );
        }
    }

    /// The refusals keep their places beside the read of the cell. A step
    /// with nothing to decide, and a choice the `index` step does not
    /// offer, are refused before the cell is read, so a held cell does not
    /// answer in their place. With the `embeddings` feature the `model`
    /// step reads the cell before it takes its choice, so there the held
    /// cell answers first.
    #[tokio::test]
    async fn a_decisions_refusals_keep_their_places_beside_the_cell() {
        let tenant = tenant(false);
        let _held = tenant
            .state
            .workspace
            .cell
            .try_write()
            .expect("a free cell");
        for (body, words) in decisions_not_offered() {
            let response = send(&tenant.state, "POST", DECISION, Some(body)).await;
            let behind_the_cell = cfg!(feature = "embeddings") && body.contains("model");
            if behind_the_cell {
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{body}");
                assert_eq!(
                    json(response).await,
                    serde_json::json!({"error": crate::error::WORKSPACE_BUSY}),
                    "{body}"
                );
            } else {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
                assert_eq!(
                    json(response).await,
                    serde_json::json!({"error": words}),
                    "{body}"
                );
            }
        }
    }

    /// Semantic search is not turned on for a workspace whose embedding
    /// model is not on disk: 409 `model_not_downloaded`, naming the model
    /// and where to ask for it, with the flag as it was, no rebuild asked,
    /// no record, and the operation never at its write.
    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn a_semantic_enable_with_no_model_on_disk_writes_nothing() {
        let case = semantic_enable_case();
        let tenant = tenant(false);
        tenant
            .state
            .workspace
            .gate
            .test_witness()
            .say_model_look(false);
        let before = standing(&tenant, &case).await;
        let at_its_write = disturb_at(&tenant, Step::Released, advance);
        let response = send(&tenant.state, case.method, case.uri, case.body).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(issued(&response).ticket, "the request was minted");
        let answer = json(response).await;
        assert_eq!(answer["code"], "model_not_downloaded", "{answer}");
        assert_eq!(
            answer["model_id"],
            chan_workspace::DEFAULT_MODEL,
            "{answer}"
        );
        assert_eq!(answer["download_endpoint"], SEMANTIC_DOWNLOAD, "{answer}");
        assert_eq!(
            at_its_write.load(Ordering::SeqCst),
            0,
            "the operation came to its write"
        );
        let log = tenant.state.workspace.gate.test_witness();
        assert_eq!(log.effects(), []);
        assert_eq!(log.admissions(), []);
        assert_eq!(stands(&tenant, &case), before);
    }

    /// The flag that turns semantic search on and the rebuild it asks are
    /// of the one cell the operation read. With the cell held from the
    /// moment the operation let it go, by a hold that begins no generation,
    /// the flag is written, the rebuild is asked of the indexer the
    /// operation took with the workspace, and the view handed back is of
    /// that cell. A rebuild asked through another look at the cell would
    /// be skipped behind the hold, with the flag written.
    ///
    /// The operation runs on the test's own thread and the workspace's
    /// recovery is read before the test yields, so the pass it finds
    /// pending is the one the operation left.
    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn the_semantic_flag_and_its_rebuild_are_of_the_one_cell_the_operation_read() {
        let tenant = tenant(false);
        tenant
            .state
            .workspace
            .gate
            .test_witness()
            .say_model_look(true);
        let before = asked(&tenant.workspace).await;
        let admit = minted_admit::<PostSemanticEnable>(&tenant.state, SEMANTIC_ENABLE, ()).await;
        let held = hold_cell_at(&tenant, Step::Released, false);
        let view = tenant
            .state
            .workspace
            .op_set_semantic(admit)
            .expect("semantic search is turned on");
        let recovery = tenant.workspace.recovery_status();
        assert!(tenant.workspace.semantic_enabled().expect("the flag"));
        assert!(recovery.generation > before, "{recovery:?}");
        assert_eq!(
            recovery.pending.map(|pass| pass.action),
            Some(RecoveryAction::FullRebuild),
            "the rebuild was asked of the indexer of the cell the flag was written in: \
             {recovery:?}"
        );
        assert_view_of_the_held_cell(&tenant, &held, &view, "semantic enable");
    }

    /// The other operations of the semantic rows that hand back a view hand
    /// back the view of the cell they wrote in, with the cell held from the
    /// moment they let it go.
    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn the_view_a_semantic_operation_hands_back_is_of_the_cell_it_wrote() {
        let tenant = tenant(false);
        tenant
            .workspace
            .set_semantic_enabled(true)
            .expect("semantic on");
        let held = hold_cell_at(&tenant, Step::Released, false);
        let admit = minted_admit::<PostSemanticDisable>(&tenant.state, SEMANTIC_DISABLE, ()).await;
        let view = tenant
            .state
            .workspace
            .op_set_semantic(admit)
            .expect("semantic search is turned off");
        assert!(!tenant.workspace.semantic_enabled().expect("the flag"));
        assert_view_of_the_held_cell(&tenant, &held, &view, "semantic disable");

        let held = hold_cell_at(&tenant, Step::Released, false);
        let admit = minted_admit::<PatchSemanticModel>(
            &tenant.state,
            SEMANTIC_MODEL,
            OTHER_MODEL.to_owned(),
        )
        .await;
        let view = tenant
            .state
            .workspace
            .op_set_semantic_model(admit)
            .expect("the model is stored");
        assert_eq!(
            tenant.workspace.semantic_model().expect("the model"),
            OTHER_MODEL
        );
        assert_view_of_the_held_cell(&tenant, &held, &view, "semantic model");
    }

    #[cfg(feature = "embeddings")]
    fn hand_download<'a>(runs: &'a Tenant, mints: &'a Tenant) -> Handed<'a> {
        handed::<PostSemanticDownload, _, _>(
            runs,
            mints,
            SEMANTIC_DOWNLOAD,
            (),
            TenantWorkspace::op_download_semantic_model,
        )
    }

    /// A model download is admitted in the generation its request was
    /// minted in and writes nothing of the workspace: the operation hands
    /// back a view of the cell as it is and records the admission. The
    /// fetch reaches the network, so no test sends the request: the
    /// operation is handed an admit the row's own mint and extractor made,
    /// and the row's handler does not run.
    #[cfg(feature = "embeddings")]
    #[tokio::test]
    async fn a_model_download_is_admitted_in_its_generation() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let admit =
            minted_admit::<PostSemanticDownload>(&tenant.state, SEMANTIC_DOWNLOAD, ()).await;
        let view = tenant
            .state
            .workspace
            .op_download_semantic_model(admit)
            .expect("the download is admitted");
        assert!(view.test_same_workspace(&tenant.workspace));
        assert!(view.still_current().is_ok());
        let effects = tenant.state.workspace.gate.test_witness().effects();
        let [record] = effects.as_slice() else {
            panic!("one record of the admission: {effects:?}");
        };
        assert_eq!(
            (record.generation, &record.effect),
            (
                tenant.state.workspace.gate.test_generation(),
                &Effect::Admin {
                    op: OpId::DownloadSemanticModel,
                    setting: "semantic_model",
                    value: "download".into(),
                }
            )
        );
        assert_eq!(tenant.state.workspace.gate.test_witness().admissions(), []);
        assert_eq!(tenant.workspace.recovery_status().generation, before);

        assert_refusals_off_the_route("model download", hand_download).await;

        // The settings guard sits outside the row's mint. The request is
        // sent to a tenant with an empty cell, which the operation refuses
        // ahead of any fetch whatever the guard does.
        let guarded = make_test_state(true);
        let response = send(&guarded, "POST", SEMANTIC_DOWNLOAD, None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.extensions().get::<MintWitness>(), None);
        assert_eq!(guarded.workspace.gate.test_witness().effects(), []);
    }
}
