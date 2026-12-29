//! Draft reads: the rows of the drafts list, the shape of one draft and the
//! paths a terminal is handed. Each pins its draft by name and lifetime id
//! here and reads under the pin, so a draft that is closing is told from one
//! that is gone. No pin leaves this module, and a draft's place on disk
//! leaves it only as a display string.

use std::sync::Arc;

use chan_workspace::{ChanError, DraftInspection, Workspace};
use serde::Serialize;

use super::warnings::{workspace_warnings, WorkspaceWarning};
use super::{ReadRefused, WorkspaceReadView};
use crate::routes::files::{FileIdentity, FileRoot};

#[derive(Serialize)]
struct DraftListRow {
    name: String,
    primary: FileIdentity,
    has_attachments: bool,
    busy: bool,
}

/// The drafts list as its route answers it: the drafts that can be opened,
/// and the warnings of the store and of the rows that cannot.
#[derive(Serialize)]
pub(crate) struct DraftList {
    drafts: Vec<DraftListRow>,
    warnings: Vec<WorkspaceWarning>,
}

/// A file of a draft as a request names it: the draft's bare name, the
/// lifetime id the request holds for it, and the file's path under the
/// draft capability root, whose first component is that name.
#[derive(Clone, Copy)]
pub(crate) struct DraftSource<'a> {
    pub(crate) name: &'a str,
    pub(crate) id: &'a str,
    pub(crate) path: &'a str,
}

impl WorkspaceReadView {
    /// The drafts list. Each draft is pinned by the id it has when it is
    /// read and inspected under the pin; one whose pin is refused while the
    /// same lifetime is still there is a busy row, one that went meanwhile
    /// is left out, and a broken one is a warning at its place in the store.
    /// A store the preflight refuses answers its warnings and no draft.
    /// Blocking. It runs the view's final check.
    pub(crate) fn draft_rows(&self) -> Result<DraftList, ReadRefused<ChanError>> {
        let outcome = list_drafts_sync(&self.pinned);
        self.settle(outcome)
    }

    /// The shape of the draft `source` names: the draft is pinned by its
    /// name and id, a stale or retired id being refused, `source.path` is
    /// checked to be a file of that lifetime, and the draft is inspected
    /// under the pin. Blocking. It runs the view's final check.
    pub(crate) fn inspect_draft_source(
        &self,
        source: DraftSource<'_>,
    ) -> Result<DraftInspection, ReadRefused<ChanError>> {
        let outcome = inspect_pinned(&self.pinned, source);
        self.settle(outcome)
    }

    /// The absolute path of each of `sources` for a terminal on this
    /// machine, in their order, as display strings. Each draft is pinned by
    /// its name and id, its file is checked to be a regular file of that
    /// lifetime, and the pin is let go before the next. The first source
    /// that is refused is the read's error. Blocking. It runs the view's
    /// final check.
    pub(crate) fn draft_terminal_paths(
        &self,
        sources: &[DraftSource<'_>],
    ) -> Result<Vec<String>, ReadRefused<ChanError>> {
        let outcome = terminal_paths(&self.pinned, sources);
        self.settle(outcome)
    }
}

fn inspect_pinned(
    workspace: &Arc<Workspace>,
    source: DraftSource<'_>,
) -> Result<DraftInspection, ChanError> {
    let pin = workspace.pin_draft(source.name, source.id)?;
    pin.workspace()
        .draft_files()?
        .check_file(source.path, source.id)?;
    pin.workspace().inspect_draft(source.name)
}

fn terminal_paths(
    workspace: &Arc<Workspace>,
    sources: &[DraftSource<'_>],
) -> Result<Vec<String>, ChanError> {
    let mut paths = Vec::with_capacity(sources.len());
    for source in sources {
        let pin = workspace.pin_draft(source.name, source.id)?;
        let absolute = pin
            .workspace()
            .draft_files()?
            .terminal_path(source.path, pin.id())?;
        paths.push(absolute.to_string_lossy().into_owned());
    }
    Ok(paths)
}

fn list_drafts_sync(
    workspace: &Arc<chan_workspace::Workspace>,
) -> Result<DraftList, chan_workspace::ChanError> {
    let mut warnings = workspace_warnings(workspace);
    if warnings
        .iter()
        .any(|warning| warning.kind == "draft_preflight_failed")
    {
        return Ok(DraftList {
            drafts: Vec::new(),
            warnings,
        });
    }
    let mut drafts = Vec::new();
    for draft in workspace.list_drafts()? {
        if warnings.iter().any(|warning| {
            warning.kind == "broken_draft"
                && warning.draft_name.as_deref() == Some(draft.name.as_str())
        }) {
            continue;
        }
        let id = match workspace.draft_id(&draft.name) {
            Ok(id) => id,
            Err(chan_workspace::ChanError::NotFound(_)) => continue,
            Err(error) => {
                warnings.push(broken_row_warning(&draft, error)?);
                continue;
            }
        };
        let pin = match workspace.pin_draft(&draft.name, &id) {
            Ok(pin) => pin,
            Err(
                chan_workspace::ChanError::StaleDraft { .. }
                | chan_workspace::ChanError::BusyDraft { .. },
            ) => {
                // A row can disappear or be replaced after enumeration.
                // Only the same still-present lifetime can be closing.
                match workspace.draft_id(&draft.name) {
                    Ok(current) if current == id => {
                        drafts.push(busy_draft_row(workspace, &draft, id));
                    }
                    Ok(_) | Err(chan_workspace::ChanError::NotFound(_)) => {}
                    Err(error) => warnings.push(broken_row_warning(&draft, error)?),
                }
                continue;
            }
            Err(chan_workspace::ChanError::NotFound(_)) => continue,
            Err(error) => {
                warnings.push(broken_row_warning(&draft, error)?);
                continue;
            }
        };
        let info = match pin.workspace().inspect_draft(&draft.name) {
            Ok(info) => info,
            Err(chan_workspace::ChanError::NotFound(_)) => continue,
            Err(error) => {
                warnings.push(draft_row_warning(
                    &draft,
                    "broken_draft",
                    error.to_string(),
                    Some(FileIdentity::draft(draft.name.clone(), id)),
                ));
                continue;
            }
        };
        drafts.push(DraftListRow {
            primary: FileIdentity::draft(format!("{}/{}", draft.name, info.primary_path), id),
            name: draft.name,
            has_attachments: info.has_attachments,
            busy: false,
        });
    }
    Ok(DraftList { drafts, warnings })
}

fn busy_draft_row(
    workspace: &chan_workspace::Workspace,
    draft: &chan_workspace::DraftRef,
    id: String,
) -> DraftListRow {
    // Inspection is a read and takes no draft permit. If the closing
    // lifecycle has already moved the files, the bare-name source still
    // carries the lifetime the client needs to keep its tab alive.
    let (path, has_attachments) = match workspace.inspect_draft(&draft.name) {
        Ok(info) => (
            format!("{}/{}", draft.name, info.primary_path),
            info.has_attachments,
        ),
        Err(_) => (draft.name.clone(), false),
    };
    DraftListRow {
        name: draft.name.clone(),
        primary: FileIdentity::draft(path, id),
        has_attachments,
        busy: true,
    }
}

/// Classify a failed read of one row. A broken draft is that draft's own
/// fault and becomes its warning, named by its bare-name source so the
/// client can discard it. Any other error is the workspace's, such as a
/// missing or unreachable root, and fails the list as a whole.
fn broken_row_warning(
    draft: &chan_workspace::DraftRef,
    error: chan_workspace::ChanError,
) -> Result<WorkspaceWarning, chan_workspace::ChanError> {
    match error {
        chan_workspace::ChanError::DraftBroken { .. } => Ok(draft_row_warning(
            draft,
            "broken_draft",
            error.to_string(),
            Some(FileIdentity {
                root: FileRoot::Draft,
                path: draft.name.clone(),
                draft_id: None,
            }),
        )),
        error => Err(error),
    }
}

fn draft_row_warning(
    draft: &chan_workspace::DraftRef,
    kind: &'static str,
    message: String,
    source: Option<FileIdentity>,
) -> WorkspaceWarning {
    WorkspaceWarning {
        kind,
        path: draft.abs.to_string_lossy().into_owned(),
        message,
        source,
        draft_name: Some(draft.name.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_broken_draft_becomes_its_rows_warning() {
        let draft = chan_workspace::DraftRef {
            name: "untitled".into(),
            abs: "/sidecar/Drafts/untitled".into(),
        };
        let broken = chan_workspace::ChanError::DraftBroken {
            name: "untitled".into(),
            message: "draft identity is unavailable".into(),
        };
        let warning = broken_row_warning(&draft, broken).unwrap();
        assert_eq!(warning.draft_name.as_deref(), Some("untitled"));
        let wire = serde_json::to_value(&warning).unwrap();
        assert_eq!(wire["kind"], "broken_draft");
        assert_eq!(wire["path"], "/sidecar/Drafts/untitled");
        assert_eq!(
            wire["source"],
            serde_json::json!({"root": "draft", "path": "untitled"})
        );

        let missing = chan_workspace::ChanError::WorkspaceRootMissing("/gone".into());
        assert!(matches!(
            broken_row_warning(&draft, missing),
            Err(chan_workspace::ChanError::WorkspaceRootMissing(_))
        ));
        let unavailable = chan_workspace::ChanError::RootUnavailable {
            path: "/stalled".into(),
            reason: "transport endpoint is not connected".into(),
        };
        assert!(matches!(
            broken_row_warning(&draft, unavailable),
            Err(chan_workspace::ChanError::RootUnavailable { .. })
        ));
    }
}
