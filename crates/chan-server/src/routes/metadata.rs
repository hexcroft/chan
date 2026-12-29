//! Chan metadata archive routes.
//!
//! The CLI owns path-based import/export commands. The web surface
//! exposes browser-safe archive endpoints without giving the browser
//! host filesystem paths.
//!
//! The export is answered here. The import's handler reads its request's
//! multipart body to the end, binds the archive and the flags it carried to
//! its row's admit and hands the admit to the tenant's operation, which
//! swaps the workspace and lives with the other swaps in
//! `crate::path_gate::lifecycle::metadata`. The refusals over unsaved text
//! that a reset, an import, a close or a removal answer with are built here,
//! with their words.

use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::error::{err, err_code, err_from};
use crate::extract::Multipart;
use crate::path_gate::doc_sessions::recovery::Unsettled;
use crate::path_gate::read::MetadataExport;
use crate::path_gate::{endpoint, ImportArchive, Row};
use crate::routes::run_blocking;
use crate::state::AppState;

#[cfg(all(test, unix))]
pub(crate) use crate::path_gate::lifecycle::metadata::install_test_session_close_gate;
#[cfg(all(test, unix))]
pub(crate) use crate::path_gate::lifecycle::metadata::on_test_cell_fill;
#[cfg(test)]
pub(crate) use crate::path_gate::lifecycle::metadata::EditorFreeze;
pub(crate) use crate::path_gate::lifecycle::metadata::{
    hold_editors, load_editor_recoveries, HoldClaim,
};

/// `POST /api/metadata/import`: the archive and the flags the request's
/// multipart body carries, read to its end and bound to the row's admit, for
/// [`crate::path_gate::TenantWorkspace::op_metadata_import`]. A body that
/// cannot be read, that holds no `file` part or whose archive is empty is
/// answered 400 here, with its row's admit never made.
pub async fn api_metadata_import(
    row: Row<endpoint::PostMetadataImport>,
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> Response {
    let mut archive_bytes: Option<Vec<u8>> = None;
    let mut rescan = true;
    let mut force_scm = false;

    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                let name = field.name().unwrap_or("").to_owned();
                match name.as_str() {
                    "file" if archive_bytes.is_none() => match field.bytes().await {
                        Ok(bytes) => archive_bytes = Some(bytes.to_vec()),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    "rescan" => match field.text().await {
                        Ok(value) => rescan = parse_bool_field(&value),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    "force_scm" => match field.text().await {
                        Ok(value) => force_scm = parse_bool_field(&value),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    _ => {
                        let _ = field.bytes().await;
                    }
                }
            }
            Ok(None) => break,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("multipart parse: {e}")),
        }
    }

    let Some(bytes) = archive_bytes else {
        return err(
            StatusCode::BAD_REQUEST,
            "missing `file` part in multipart body".into(),
        );
    };
    if bytes.is_empty() {
        return err(StatusCode::BAD_REQUEST, "empty metadata archive".into());
    }

    let archive = ImportArchive {
        bytes,
        rescan,
        force_scm,
    };
    state
        .workspace
        .op_metadata_import(&state, row.admit(archive))
        .await
}

struct MetadataExportDownload {
    bytes: Vec<u8>,
    filename: String,
    files: usize,
    size: u64,
}

pub async fn api_metadata_export(State(state): State<Arc<AppState>>) -> Response {
    let tenant = state.workspace.clone();
    let result = run_blocking("export metadata", move || {
        tenant.export_metadata(env!("CARGO_PKG_VERSION").to_string())
    })
    .await;

    match result {
        Ok(Ok(export)) => metadata_download_response(MetadataExportDownload::of(export)),
        Ok(Err(e)) => err_from(&e),
        Err(failed) => failed.into_response(),
    }
}

impl MetadataExportDownload {
    /// The download of `export`, named after the metadata key it came from.
    fn of(export: MetadataExport) -> Self {
        Self {
            filename: format!(
                "chan-metadata-{}.tar.zst",
                safe_filename_fragment(&export.source_metadata_key)
            ),
            bytes: export.bytes,
            files: export.files,
            size: export.size,
        }
    }
}

fn metadata_download_response(download: MetadataExportDownload) -> Response {
    let mut response = download.bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zstd"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{}\"", download.filename))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    if let Ok(value) = HeaderValue::from_str(&download.files.to_string()) {
        headers.insert("x-chan-metadata-files", value);
    }
    if let Ok(value) = HeaderValue::from_str(&download.size.to_string()) {
        headers.insert("x-chan-metadata-bytes", value);
    }
    response
}

/// What a reset or an import refused over, beside the sentence: the paths
/// whose text no file holds, when there are any, the records among them this
/// reader cannot use, with where each is and why, and the drafts: those that
/// now hold the text of some of those paths (`path` and `draft`), and those
/// a wipe of the drafts would lose, which hold text (`draft` alone).
#[derive(serde::Serialize)]
struct UnsavedText<'a> {
    paths: &'a [String],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unusable: Vec<UnusableView<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unreadable: Vec<UnreadableView<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    drafts: Vec<DraftView<'a>>,
}

#[derive(serde::Serialize)]
struct DraftView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    draft: &'a str,
}

#[derive(serde::Serialize)]
struct UnusableView<'a> {
    path: &'a str,
    record: String,
    reason: &'a str,
}

#[derive(serde::Serialize)]
struct UnreadableView<'a> {
    path: &'a str,
    record: String,
}

/// A draft that holds the text of `path`, whose file is gone: an open made
/// it of the path's recovery record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct KeptDraft {
    pub(crate) path: String,
    pub(crate) draft: String,
}

/// The `409 unsaved_documents` refusal of an operation that would close or
/// wipe `unsettled`, with [`unsaved_text_sentence`] and the paths, records
/// and drafts beside it.
pub(crate) fn unsaved_text_refusal(
    unsettled: &Unsettled,
    drafts: &[KeptDraft],
    why: &str,
    consequence: &str,
) -> Response {
    err_code(
        StatusCode::CONFLICT,
        unsaved_text_sentence(unsettled, drafts, why, consequence),
        "unsaved_documents",
        UnsavedText {
            paths: &unsettled.paths,
            unusable: unsettled
                .unusable
                .iter()
                .map(|aside| UnusableView {
                    path: &aside.path,
                    record: aside.record.to_string_lossy().into_owned(),
                    reason: &aside.reason,
                })
                .collect(),
            unreadable: unsettled
                .unreadable
                .iter()
                .map(|record| UnreadableView {
                    path: &record.path,
                    record: record.record.to_string_lossy().into_owned(),
                })
                .collect(),
            drafts: drafts
                .iter()
                .map(|kept| DraftView {
                    path: Some(&kept.path),
                    draft: &kept.draft,
                })
                .chain(held_drafts(unsettled, drafts).map(|draft| DraftView { path: None, draft }))
                .collect(),
        },
    )
}

/// The drafts of `unsettled` that hold text, beside the `kept` drafts that
/// hold the text of a gone file, each named once.
fn held_drafts<'a>(
    unsettled: &'a Unsettled,
    kept: &'a [KeptDraft],
) -> impl Iterator<Item = &'a str> {
    unsettled
        .drafts
        .iter()
        .filter(|draft| !kept.iter().any(|kept| &kept.draft == *draft))
        .map(String::as_str)
}

/// The sentence of a refusal over `unsettled`: the paths, `why` their text
/// may not be on disk, and `consequence`, what the operation would have done
/// and that it did nothing; then, when a path is a directory whose records
/// cannot be read, to fix that directory's permissions; then where each
/// record this reader cannot use was set aside, why, and how to clear it;
/// then where each record a read failed on is, and to fix its permissions;
/// then which draft holds the text of a path whose file is gone; then which
/// drafts hold text a wipe of the drafts would lose, and how to clear them.
fn unsaved_text_sentence(
    unsettled: &Unsettled,
    drafts: &[KeptDraft],
    why: &str,
    consequence: &str,
) -> String {
    let mut sentence = if unsettled.paths.is_empty() {
        format!("unsaved text: drafts hold text that is in no file; {consequence}")
    } else {
        format!(
            "unsaved text: {} not written to disk ({why}); {consequence}",
            unsettled.paths.join(", ")
        )
    };
    if unsettled.paths.iter().any(|path| path.ends_with('/')) {
        sentence.push_str(
            ". A path ending in / is a directory whose recovery copies chan cannot read \
             (./ for all of them): fix the permissions of the recovery store's directory \
             for it so chan can read it, then try again",
        );
    }
    if !unsettled.unusable.is_empty() {
        let records: Vec<String> = unsettled
            .unusable
            .iter()
            .map(|aside| {
                format!(
                    "{} at {} ({})",
                    aside.path,
                    aside.record.display(),
                    aside.reason
                )
            })
            .collect();
        sentence.push_str(&format!(
            ". Recovery copies chan cannot use were set aside: {}; remove each such file once \
             nothing in it is needed, then try again",
            records.join("; ")
        ));
    }
    if !unsettled.unreadable.is_empty() {
        let records: Vec<String> = unsettled
            .unreadable
            .iter()
            .map(|record| format!("{} at {}", record.path, record.record.display()))
            .collect();
        sentence.push_str(&format!(
            ". Recovery copies chan cannot read: {}; fix the permissions of each so chan can \
             read it, then try again",
            records.join("; ")
        ));
    }
    if !drafts.is_empty() {
        sentence.push_str(&kept_drafts_sentence(drafts));
    }
    let held: Vec<&str> = held_drafts(unsettled, drafts).collect();
    if !held.is_empty() {
        sentence.push_str(&format!(
            ". Drafts hold text that exists nowhere else: {}; save each as a file or discard \
             it in the open workspace, then try again",
            held.join(", ")
        ));
    }
    sentence
}

/// Why text the record store holds may not be on disk, as a wipe of the
/// store refuses over it.
pub(crate) const UNSETTLED_WHY: &str = "a failed write, an unresolved conflict, a file that is \
     gone, or a recovery copy that cannot be read";

/// The words of a wipe the guard over the editor recovery store and the
/// drafts refused
/// ([`ChanError::UnsavedRecoveryText`](chan_workspace::ChanError::UnsavedRecoveryText)):
/// the guard's own (where the store and the drafts are, what they hold or
/// could not read, and to fix the permissions of a part it could not read),
/// then what clears each of the rest: text in a recovery copy in use is saved
/// or resolved by opening the workspace; a copy set aside as one chan cannot
/// use, every file of it named where it is, a document's together and its
/// record before its journal, is removed once nothing in it is needed; a draft
/// is saved as a file or deleted from the open workspace. `kept` are the
/// drafts that hold the text of a gone file whose record a reopen turned into
/// a draft. A forget of the workspace at `forgetting` also names the discard
/// that forgets it anyway, for a workspace that cannot be opened (its folder
/// gone or unreachable). Another error is its own words.
pub(crate) fn held_records_sentence(
    error: &chan_workspace::ChanError,
    kept: &[KeptDraft],
    forgetting: Option<&Path>,
) -> String {
    use chan_workspace::sidecar_store::{group_held_files, RECOVERY_RECORDS, RECOVERY_SET_ASIDE};
    let chan_workspace::ChanError::UnsavedRecoveryText {
        store,
        records,
        drafts,
        ..
    } = error
    else {
        return error.to_string();
    };
    let in_dir = |dir: &str, record: &String| {
        record
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    let mut ways = Vec::new();
    if records
        .iter()
        .any(|record| in_dir(RECOVERY_RECORDS, record))
    {
        ways.push(
            "open the workspace to save or resolve the text of its recovery copies".to_string(),
        );
    }
    // Every file set aside is listed, a document's together and its record
    // first, as the guard groups them: the guard's own order is by name,
    // which puts a journal before its record.
    let aside: Vec<String> = group_held_files(records)
        .into_iter()
        .flat_map(|group| group.files)
        .filter(|record| in_dir(RECOVERY_SET_ASIDE, record))
        .map(|record| store.join(record).display().to_string())
        .collect();
    if !aside.is_empty() {
        ways.push(format!(
            "remove each recovery copy chan set aside as one it cannot use ({}) once nothing in \
             it is needed",
            aside.join(", ")
        ));
    }
    if drafts.iter().any(|draft| draft != "./") {
        ways.push("open the workspace to save each draft as a file or delete it".to_string());
    }
    let mut sentence = format!("{UNSAVED_TEXT}{error}");
    if !ways.is_empty() {
        sentence.push_str(&format!(
            ". To keep or clear that text: {}",
            ways.join("; ")
        ));
    }
    if !kept.is_empty() {
        sentence.push_str(&kept_drafts_sentence(kept));
    }
    if let Some(root) = forgetting {
        sentence.push_str(&discard_sentence(root));
    }
    sentence
}

/// How to let go of the unsaved text of the workspace at `root`, after a
/// refusal's words: a forget that discards it, its root quoted so the
/// command pastes into a shell whatever the root holds.
fn discard_sentence(root: &Path) -> String {
    format!(
        "; or, if none of it is needed, forget the workspace and discard that text with \
         `chan workspace forget --discard-unsaved {}`",
        shell_word(&root.to_string_lossy())
    )
}

/// `text` as one word of the shell a person types a command into: POSIX
/// single quotes, or PowerShell's on Windows, each doubling or escaping a
/// single quote inside.
fn shell_word(text: &str) -> String {
    #[cfg(not(windows))]
    {
        super::team_config::sh_squote(text)
    }
    #[cfg(windows)]
    {
        format!("'{}'", text.replace('\'', "''"))
    }
}

/// The words of a refusal of a close or a removal whose hold on the
/// workspace's editors found text in neither its file nor its record
/// ([`Error::UnwrittenText`](chan_library::Error::UnwrittenText)): the
/// error's own, which say how to keep that text, and, where the caller names
/// the workspace's `root`, how to let go of it. Another error is its own
/// words.
pub fn unwritten_text_sentence(error: &chan_library::Error, root: Option<&Path>) -> String {
    let mut sentence = error.to_string();
    if let (chan_library::Error::UnwrittenText { .. }, Some(root)) = (error, root) {
        sentence.push_str(&discard_sentence(root));
    }
    sentence
}

/// Where the text of gone files is kept now: in the drafts a reopen made of
/// their records, which a wipe that goes ahead removes too.
fn kept_drafts_sentence(kept: &[KeptDraft]) -> String {
    let kept: Vec<String> = kept
        .iter()
        .map(|kept| format!("{} in the draft {}", kept.path, kept.draft))
        .collect();
    format!(
        ". The text of a file that is gone is kept as a draft: {}; a wipe refuses over that \
         draft until it is saved as a file or discarded",
        kept.join(", ")
    )
}

/// The `409 unsaved_documents` refusal of a wipe the guard over the editor
/// recovery store and the drafts refused, with [`held_records_sentence`]:
/// `paths`, the workspace paths the records and the unreadable parts are
/// for, beside `store`, the store's directory, `records` and, when any,
/// `unreadable`, relative to it; and, when any, `drafts`, each a draft the
/// guard found (`draft`, its name in `drafts_dir`) or one a reopen made of a
/// gone file's record (`path` and `draft`, from `kept`). Another error
/// answers as [`err_from`] maps it.
pub(crate) fn held_records_refusal(
    error: &chan_workspace::ChanError,
    kept: &[KeptDraft],
    forgetting: Option<&Path>,
) -> Response {
    let chan_workspace::ChanError::UnsavedRecoveryText {
        store,
        records,
        unreadable,
        drafts,
    } = error
    else {
        return err_from(error);
    };
    #[derive(serde::Serialize)]
    struct DraftView<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<&'a str>,
        draft: &'a str,
    }
    #[derive(serde::Serialize)]
    struct HeldRecords<'a> {
        paths: Vec<String>,
        store: String,
        records: &'a [String],
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        unreadable: &'a [String],
        #[serde(skip_serializing_if = "Option::is_none")]
        drafts_dir: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        drafts: Vec<DraftView<'a>>,
    }
    let held_drafts = drafts
        .iter()
        .map(|draft| DraftView { path: None, draft })
        .chain(kept.iter().map(|kept| DraftView {
            path: Some(&kept.path),
            draft: &kept.draft,
        }))
        .collect();
    err_code(
        StatusCode::CONFLICT,
        held_records_sentence(error, kept, forgetting),
        "unsaved_documents",
        HeldRecords {
            paths: crate::path_gate::doc_sessions::recovery::held_paths(records, unreadable),
            store: store.to_string_lossy().into_owned(),
            records,
            unreadable,
            drafts_dir: error
                .held_drafts_dir()
                .filter(|_| !drafts.is_empty())
                .map(|dir| dir.to_string_lossy().into_owned()),
            drafts: held_drafts,
        },
    )
}

/// What every refusal over unsaved text begins with, after what the answer
/// names it does to which path: the guard's words, and a removal's hold on a
/// mounted workspace's editors alike.
const UNSAVED_TEXT: &str = "unsaved text: ";

/// The words a removal of the workspace at `root` answers with when the
/// guard over its recovery records and drafts, or its hold on its editors,
/// refused it over unsaved text; `None` for another error. A desktop and a
/// control socket answer with them, behind what they were doing to which
/// path, and a CLI tells them apart by [`answers_unsaved_text`].
pub fn removal_refusal_sentence(error: &chan_library::Error, root: &Path) -> Option<String> {
    match error {
        chan_library::Error::Core(
            error @ chan_workspace::ChanError::UnsavedRecoveryText { .. },
        ) => Some(held_records_sentence(error, &[], Some(root))),
        error @ chan_library::Error::UnwrittenText { .. } => {
            Some(unwritten_text_sentence(error, Some(root)))
        }
        _ => None,
    }
}

/// Whether a host's answer to a removal or a close, as `doing path: words`,
/// is a refusal over unsaved text ([`removal_refusal_sentence`], or a hold
/// on the editors that found text in neither file nor record).
pub fn answers_unsaved_text(message: &str) -> bool {
    message.contains(&format!(": {UNSAVED_TEXT}"))
}

/// The words of a refusal over unsaved text without what the host was doing
/// to which path ([`answers_unsaved_text`]), for a caller that names the
/// path itself; another answer whole.
pub fn unsaved_text_words(message: &str) -> &str {
    match message.find(&format!(": {UNSAVED_TEXT}")) {
        Some(at) => &message[at + 2..],
        None => message,
    }
}

/// The `409 unsaved_documents` refusal of a removal or a turn-off of a
/// mounted workspace whose text reached neither its file nor its recovery
/// record ([`Error::UnwrittenText`](chan_library::Error::UnwrittenText)),
/// refused before the close closed anything, with the paths beside its
/// words ([`unwritten_text_sentence`], naming the forget that discards the
/// text when `root` is known). Another error answers as a server fault.
pub(crate) fn unwritten_text_refusal(error: &chan_library::Error, root: Option<&Path>) -> Response {
    let chan_library::Error::UnwrittenText { paths } = error else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
    };
    err_code(
        StatusCode::CONFLICT,
        unwritten_text_sentence(error, root),
        "unsaved_documents",
        serde_json::json!({ "paths": paths }),
    )
}

fn parse_bool_field(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    matches!(value.as_str(), "true" | "1" | "yes" | "on")
}

fn safe_filename_fragment(value: &str) -> String {
    let out: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "workspace".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host's refusal of a removal over unsaved text, in the words a
    /// control socket and a desktop answer with behind what they were doing
    /// to which path, is read as that refusal, from the guard and from the
    /// editors' hold alike; another answer is not.
    #[test]
    fn a_removal_refused_over_unsaved_text_is_read_as_that_refusal() {
        let root = Path::new("/srv/notes");
        let guard = chan_library::Error::Core(chan_workspace::ChanError::UnsavedRecoveryText {
            store: "/home/u/.chan/workspaces/k/editor-sessions".into(),
            records: vec!["v1/documents/a.md.json".into()],
            unreadable: Vec::new(),
            drafts: vec!["untitled-1".into()],
        });
        let hold = chan_library::Error::UnwrittenText {
            paths: vec!["a.md".into()],
        };
        for refused in [&guard, &hold] {
            let words = removal_refusal_sentence(refused, root).expect("a refusal's words");
            let answer = format!("removing {}: {words}", root.display());
            assert!(answers_unsaved_text(&answer), "{answer}");
        }
        assert!(
            removal_refusal_sentence(&guard, root)
                .is_some_and(|words| words.contains("untitled-1") && words.contains("draft")),
            "the refusal does not name the draft"
        );
        for other in [
            "removing /srv/notes: workspace is still releasing; retry",
            r#"{"error":"live_terminals","active_terminals":2}"#,
            "no workspace registered for /srv/notes",
            "removing /srv/unsaved text/notes: workspace is locked",
        ] {
            assert!(!answers_unsaved_text(other), "{other}");
        }
        assert!(removal_refusal_sentence(
            &chan_library::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen),
            root
        )
        .is_none());
    }

    /// The words of a refusal over text in neither its file nor its record
    /// offer only what clears it: fixing what stops the writes, saving the
    /// text elsewhere, or a forget that discards it, which a surface that
    /// knows the workspace's root names as the command to run. No close,
    /// forced or not, goes past such text. A hold that does not answer says
    /// it may be waiting on another operation, not only on the disk.
    #[test]
    fn unwritten_text_words_name_only_what_clears_it() {
        let hold = chan_library::Error::UnwrittenText {
            paths: vec!["a.md".into()],
        };
        let words = hold.to_string();
        assert!(
            words.contains("fix what stops the writes")
                && words.contains("save that text elsewhere")
                && !words.contains("forced"),
            "{words}"
        );
        let removal =
            removal_refusal_sentence(&hold, Path::new("/srv/notes")).expect("a refusal's words");
        assert!(
            removal.contains("`chan workspace forget --discard-unsaved '/srv/notes'`")
                && !removal.contains("forced"),
            "{removal}"
        );
        let still = chan_library::Error::EditorsStillWriting.to_string();
        assert!(
            still.contains("still writing, or waiting for another operation on this workspace")
                && still.ends_with(chan_library::WORKSPACE_STILL_RELEASING),
            "{still}"
        );
    }

    /// The forget that discards a workspace's unsaved text is a command a
    /// person can paste into a shell whatever its root holds: the root is
    /// quoted, a single quote in it too, in the words of a removal's
    /// refusal over text in neither file nor record and over its records.
    #[cfg(unix)]
    #[test]
    fn the_discard_command_quotes_the_root_for_a_shell() {
        let root = Path::new("/srv/my notes/it's $HOME");
        let quoted = r#"`chan workspace forget --discard-unsaved '/srv/my notes/it'\''s $HOME'`"#;
        let hold = chan_library::Error::UnwrittenText {
            paths: vec!["a.md".into()],
        };
        let records = chan_library::Error::Core(chan_workspace::ChanError::UnsavedRecoveryText {
            store: std::path::PathBuf::from("/home/me/.chan/w/editor-sessions"),
            records: vec!["v1/documents/a.md.json".into()],
            unreadable: Vec::new(),
            drafts: Vec::new(),
        });
        for refused in [hold, records] {
            let words = removal_refusal_sentence(&refused, root).expect("a refusal's words");
            assert!(words.contains(quoted), "{words}");
        }
    }

    /// A removal or a close refused before it closed anything, over text that
    /// reached neither its file nor its record, answers 409
    /// `unsaved_documents` with the paths beside its words.
    #[tokio::test]
    async fn an_unwritten_text_refusal_is_a_409_naming_the_paths() {
        let response = unwritten_text_refusal(
            &chan_library::Error::UnwrittenText {
                paths: vec!["a.md".into(), "b.excalidraw".into()],
            },
            None,
        );
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "unsaved_documents", "{body}");
        assert_eq!(
            body["paths"],
            serde_json::json!(["a.md", "b.excalidraw"]),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|said| said.starts_with("unsaved text: a.md, b.excalidraw")),
            "{body}"
        );
    }

    /// A wipe refused over a document's files in the recovery store names
    /// the document once, in its `paths` and in the guard's words, whatever
    /// files of it the store holds, and its words list every file of it set
    /// aside to remove, by its full path, its record before its journal.
    #[tokio::test]
    async fn a_refused_wipe_names_a_document_once_and_lists_its_set_aside_files_record_first() {
        let store = std::path::PathBuf::from("/home/u/.chan/workspaces/k/editor-sessions");
        let remove = |files: &[&str]| {
            let full: Vec<String> = files
                .iter()
                .map(|file| store.join(file).display().to_string())
                .collect();
            format!(
                "remove each recovery copy chan set aside as one it cannot use ({}) once nothing \
                 in it is needed",
                full.join(", ")
            )
        };
        // The files the guard holds back, in the order it sorts them, and
        // the ways the words give to keep or clear their text.
        let cases = [
            (
                "a live pair",
                vec!["v1/documents/a.md.journal", "v1/documents/a.md.json"],
                "open the workspace to save or resolve the text of its recovery copies".to_string(),
            ),
            (
                "a set-aside pair",
                vec![
                    "unusable/documents/a.md.journal",
                    "unusable/documents/a.md.json",
                ],
                remove(&[
                    "unusable/documents/a.md.json",
                    "unusable/documents/a.md.journal",
                ]),
            ),
            (
                "a journal set aside alone",
                vec!["unusable/documents/a.md.journal"],
                remove(&["unusable/documents/a.md.journal"]),
            ),
        ];
        let mut said = Vec::new();
        let mut expected = Vec::new();
        for (case, files, ways) in cases {
            let error = chan_workspace::ChanError::UnsavedRecoveryText {
                store: store.clone(),
                records: files.iter().map(|file| file.to_string()).collect(),
                unreadable: Vec::new(),
                drafts: Vec::new(),
            };
            let guard = error.to_string();
            let response = held_records_refusal(&error, &[], None);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            said.push((
                case,
                body["paths"].clone(),
                guard.matches("a.md").count(),
                body["error"].as_str().unwrap_or_default().to_string(),
            ));
            expected.push((
                case,
                serde_json::json!(["a.md"]),
                1,
                format!("{UNSAVED_TEXT}{guard}. To keep or clear that text: {ways}"),
            ));
        }
        assert_eq!(
            said, expected,
            "(the case, the paths, how often the guard's words name the document, the words)"
        );
    }

    #[test]
    fn safe_filename_fragment_strips_path_characters() {
        assert_eq!(
            safe_filename_fragment("/tmp/workspace root"),
            "tmp-workspace-root"
        );
        assert_eq!(safe_filename_fragment(""), "workspace");
    }

    #[test]
    fn export_metadata_download_returns_archive_bytes() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "hello").unwrap();
        let tenant = crate::path_gate::TenantWorkspace::test_over(lib, workspace);

        let download = MetadataExportDownload::of(tenant.export_metadata("test".into()).unwrap());

        assert!(download.filename.ends_with(".tar.zst"));
        assert!(!download.bytes.is_empty());
    }
}
