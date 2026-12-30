//! The warnings a workspace's pages show: what the draft store's preflight
//! found, and what the open-time loads of editor recovery records turned
//! into. Their paths are display strings built here, from the draft store's
//! place on disk and from what the editor registries keep.

use serde::Serialize;

use super::super::collab_sessions::{DraftCause, RecoveryNotice};
use super::super::TenantWorkspace;
use super::WorkspaceReadView;
use crate::routes::files::{FileIdentity, FileRoot};
use crate::state::StateAccessError;

#[derive(Serialize)]
pub(crate) struct WorkspaceWarning {
    pub(crate) kind: &'static str,
    pub(crate) path: String,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<FileIdentity>,
    /// Keep the scan's bare name for row matching even when the store path
    /// has a different spelling through a symlinked parent.
    #[serde(skip)]
    pub(crate) draft_name: Option<String>,
}

impl WorkspaceReadView {
    /// What the draft store's preflight found wrong, as warnings: an entry
    /// of the store that is no usable draft (kind `broken_draft`, at its
    /// place in the store) and a store that cannot be used (kind
    /// `draft_preflight_failed`, at the store's own place). Blocking: it
    /// looks at the store on disk. It runs the view's final check.
    pub(crate) fn workspace_warnings(&self) -> Result<Vec<WorkspaceWarning>, StateAccessError> {
        let warnings = workspace_warnings(&self.pinned);
        self.still_current()?;
        Ok(warnings)
    }

    /// What the open-time loads of editor recovery records turned into that
    /// the person must be told, as warnings: unsaved text from before a
    /// restart that conflicts with its file (kind `recovered_conflict`, the
    /// path the editor opens), that was kept as a draft because its file is
    /// gone (kind `recovered_draft`, naming the draft as its source), or
    /// that is in a record this reader cannot use, set aside in the chan
    /// home (kind `unusable_recovery`, its message naming that file and
    /// why). The text a conflict resolution replaced and kept as a draft is
    /// a `recovered_draft` warning too, alike but for its message, which the
    /// notice's [`DraftCause`] picks. A client that knows none of these
    /// kinds shows them as any other warning. A warning lasts while what it
    /// tells of is there: a draft the person deleted warns no more.
    /// Blocking: it looks at the disk of the view's workspace. It runs the
    /// view's final check.
    pub(crate) fn recovery_warnings(&self) -> Result<Vec<WorkspaceWarning>, StateAccessError> {
        let warnings = recovery_warnings(&self.tenant, &self.pinned);
        self.still_current()?;
        Ok(warnings)
    }
}

/// The recovery notices both of `tenant`'s editor registries still hold for
/// `workspace`, as warnings.
fn recovery_warnings(
    tenant: &TenantWorkspace,
    workspace: &chan_workspace::Workspace,
) -> Vec<WorkspaceWarning> {
    tenant
        .docs
        .recovery_notices_on_disk(workspace)
        .into_iter()
        .chain(tenant.scenes.recovery_notices_on_disk(workspace))
        .chain(tenant.recovery.notices())
        .map(|notice| match notice {
            RecoveryNotice::MoveStuck {
                intent,
                path,
                destination,
            } => WorkspaceWarning {
                kind: "move_recovery_stuck",
                message: if destination.is_empty() {
                    format!("Move recovery cannot read {path}.")
                } else {
                    format!("Move recovery stalled for {intent} ({path} to {destination}).")
                },
                path,
                draft_name: None,
                source: None,
            },
            RecoveryNotice::Conflict { path } => WorkspaceWarning {
                kind: "recovered_conflict",
                message: "unsaved text recovered after a restart conflicts with the file on \
                          disk; open it to choose which text to keep"
                    .into(),
                source: Some(FileIdentity {
                    root: FileRoot::Workspace,
                    path: path.clone(),
                    draft_id: None,
                }),
                path,
                draft_name: None,
            },
            RecoveryNotice::Draft {
                path,
                draft,
                draft_id,
                cause,
            } => WorkspaceWarning {
                kind: "recovered_draft",
                message: match cause {
                    DraftCause::Recovery => format!(
                        "unsaved text of {path} recovered after a restart was kept as this \
                         draft, because the file is gone"
                    ),
                    DraftCause::Resolution => format!(
                        "the text of {path} that resolving its conflict replaced was kept as \
                         this draft"
                    ),
                },
                source: Some(FileIdentity {
                    root: FileRoot::Draft,
                    path: draft.clone(),
                    draft_id: Some(draft_id),
                }),
                path,
                draft_name: Some(draft),
            },
            RecoveryNotice::Unusable {
                path,
                record,
                reason,
            } => WorkspaceWarning {
                kind: "unusable_recovery",
                message: format!(
                    "a recovery copy of unsaved text of {path} cannot be used ({reason}); it \
                     was set aside at {record}, and an Everything reset or a forget of this \
                     workspace refuses until that file is removed"
                ),
                source: None,
                path,
                draft_name: None,
            },
        })
        .collect()
}

/// The draft store's preflight of `workspace`, as warnings. The drafts list
/// starts from the same rows.
pub(super) fn workspace_warnings(workspace: &chan_workspace::Workspace) -> Vec<WorkspaceWarning> {
    let drafts_dir = workspace.drafts_dir();
    // A refused store can retain a symlink-spelled parent while a ready
    // store canonicalizes it. Canonicalize only the parent: `Drafts` itself
    // may be the symlink that preflight is warning about.
    let warning_dir = drafts_dir
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .map(|parent| parent.join("Drafts"))
        .unwrap_or_else(|| drafts_dir.to_path_buf());
    match workspace.draft_preflight() {
        Ok(issues) => issues
            .into_iter()
            .map(|issue| {
                let source = issue.source.map(|source| FileIdentity {
                    root: FileRoot::Draft,
                    path: issue.name.clone(),
                    draft_id: source.draft_id,
                });
                WorkspaceWarning {
                    kind: if issue.name.is_empty() {
                        "draft_preflight_failed"
                    } else {
                        "broken_draft"
                    },
                    path: if issue.name.is_empty() {
                        warning_dir.to_string_lossy().into_owned()
                    } else {
                        warning_dir.join(&issue.name).to_string_lossy().into_owned()
                    },
                    message: issue.message,
                    source,
                    draft_name: (!issue.name.is_empty()).then_some(issue.name),
                }
            })
            .collect(),
        Err(e) => vec![WorkspaceWarning {
            kind: "draft_preflight_failed",
            path: warning_dir.to_string_lossy().into_owned(),
            message: e.to_string(),
            source: None,
            draft_name: None,
        }],
    }
}
