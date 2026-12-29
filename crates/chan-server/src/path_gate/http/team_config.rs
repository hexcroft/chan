//! Team Work config, persisted INSIDE the workspace.
//!
//! Backs the Team Work dialog's New/Load flow. The dialog persists
//! its full state under a user-chosen workspace-RELATIVE directory
//! `{dir}/` (e.g. `new-team-1` or `teams/alpha`). The on-disk layout
//! is:
//!
//! ```text
//! {dir}/
//!   config.toml   the TeamConfig (users may hand-edit; revalidated
//!                 on every reload)
//!   bootstrap.md  generated team-wide process doc (tool-owned;
//!                 regenerated from config.toml on every write except
//!                 a load's (the dialog, a `load --script`
//!                 script), which keeps an existing one)
//!   tasks/        task-{from}-{to}-{n}.md  (owned by `to`, append-only)
//!   journals/     journal-{member}.md      (owned by each member)
//!   followups/    followup-{from}-{to}-{n}.md (owned by `to`)
//! ```
//!
//! A `load --script` script writes `config.toml` and `bootstrap.md` only where each is missing, preserving existing files byte for byte. A `new --script` script writes both from the supplied config and brief. The dialog keeps an existing config when its loaded form is unchanged; edited Loads save the modeled config. Every dialog Load keeps an existing bootstrap.
//!
//! Route file I/O goes through the `Workspace` facade, so the team config lives inside the same sandbox and atomic-write contract as notes content. A write, from the route or from `cs terminal team new`, is one operation of the tenant's path gate ([`write_team`]): it claims the two files, holds the folders it makes by their keys, and replaces a file's text through the document session that holds it. A file the write puts on the disk itself, through the facade, has its self-write note taken in the requesting window's name, so the watcher's create or rename event for it carries that window, while a modify event under the note, and every event under a note that names no window, is dropped as the write's own echo. A file written through its session is noted by the session's flush, which names no window, so its events are dropped for every window. `config.toml` and the generated `.md` both pass the editable-text gate. The team's `.md` docs are indexed and graphed like other workspace content. Generated scripts write files directly through the shell.

use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_workspace::paths::strip_verbatim_prefix;
use chan_workspace::{
    ChanError, FolderKept, FolderRemoval, Member, OwnedFolder, Published, TeamConfig, Workspace,
    WorkspacePath, WriteFailure,
};
use serde::Deserialize;

use crate::error::{err, err_from, err_state, path_busy_response};
use crate::extract::{Json, Query};
use crate::path_gate::doc_sessions::{Destination, DocWriter, MergedCheck};
use crate::routes::files::{
    document_writer, editors_closing, editors_frozen_response, make_folders, replace_held,
    replace_held_validated, session_path, FileRoot, HeldReplace, MutationWindowQuery, SessionWrite,
};
use crate::routes::run_blocking;
use crate::state::AppState;

/// `POST /api/team-config/read` body. `dir` is workspace-relative.
#[derive(Deserialize)]
pub struct ReadTeamConfigPayload {
    pub dir: String,
}

/// `POST /api/team-config/write` body. `dir` is workspace-relative;
/// `config` mirrors the SPA's `TeamConfigWire` shape 1:1 (it IS
/// `chan_workspace::TeamConfig`). `brief_content` is the optional brief
/// folded verbatim into the generated `bootstrap.md` (the dialog reads the
/// file client-side and sends its text, mirroring the CLI's `--brief`).
/// `keep_bootstrap` leaves an existing `bootstrap.md` as it is: the dialog's
/// Load keeps a team's bootstrap, which may carry a brief or hand edits that
/// a regenerate would drop.
/// `keep_config` leaves an existing `config.toml` byte for byte when the
/// dialog's loaded form is unchanged. Missing files are still created.
/// `root` and `draft_id` are the identity tags a file route's body may
/// carry. The write is a workspace mutation, so a body that names a draft
/// or the filesystem with them is refused.
#[derive(Deserialize)]
pub struct WriteTeamConfigPayload {
    pub dir: String,
    pub config: TeamConfig,
    #[serde(default)]
    pub brief_content: Option<String>,
    #[serde(default)]
    pub keep_bootstrap: bool,
    #[serde(default)]
    pub keep_config: bool,
    #[serde(default)]
    root: Option<FileRoot>,
    #[serde(default)]
    draft_id: Option<String>,
}

impl WriteTeamConfigPayload {
    /// Whether the body's tags name a draft or the filesystem, judged as
    /// the file routes judge a workspace mutation's tags: any `draft_id`,
    /// or a `root` that is not the workspace.
    fn refuses_workspace_identity(&self) -> bool {
        self.root.is_some_and(|root| root != FileRoot::Workspace) || self.draft_id.is_some()
    }
}

/// Up-front guard so a bad `dir` produces a clean 400 message instead
/// of a sandbox error deeper in the write path. The Workspace sandbox
/// already refuses `..` traversal, so we only reject empty + absolute
/// here. Returns the trimmed dir on success.
fn require_relative_dir(dir: &str) -> Result<String, String> {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return Err("team directory is required".into());
    }
    if trimmed.starts_with('/') {
        return Err(format!(
            "team directory must be workspace-relative, not absolute: {trimmed}"
        ));
    }
    Ok(trimmed.to_string())
}

/// Stamp `created_at` with the current time when the input config omitted
/// it. The SPA dialog always sends a timestamp; the CLI `cs terminal team
/// new` lets a hand-written config.toml omit it, so the server fills it in
/// here (RFC 3339 UTC, the survey.rs convention) before the config is
/// written or rendered into a `--script` bootstrap.
pub(crate) fn ensure_created_at(config: &mut TeamConfig) {
    if config.created_at.trim().is_empty() {
        config.created_at = chrono::Utc::now().to_rfc3339();
    }
}

/// Structural validation run on BOTH read and write. Returns the first
/// failure as a human-readable string that becomes the 400 body, so
/// the SPA's New/Load flow can surface it inline.
pub(crate) fn validate_team_config(config: &TeamConfig) -> Result<(), String> {
    if config.members.is_empty() || config.members.len() > 9 {
        return Err("team must have between 1 and 9 members".into());
    }
    let lead_count = config.members.iter().filter(|m| m.is_lead).count();
    if lead_count != 1 {
        return Err("exactly one member must be marked as lead".into());
    }
    if config.team_name.trim().is_empty() {
        return Err("team_name must not be empty".into());
    }
    if config.host_name.trim().is_empty() {
        return Err("host_name must not be empty".into());
    }
    if config.host_handle.trim().is_empty() {
        return Err("host_handle must not be empty".into());
    }
    if config.members.iter().any(|m| m.handle.trim().is_empty()) {
        return Err("every member must have a non-empty handle".into());
    }
    // A member's env reaches the same spawn as a terminal request's, under
    // the member's handle as its tab name.
    for member in &config.members {
        crate::routes::validate_terminal_env(&member.env, Some(&member.handle))
            .map_err(|error| format!("member {}: {error}", member.handle))?;
    }
    if let Some((rows, cols)) = team_grid_shape(config) {
        // The cap mirrors the 9-member cap above: the SPA dialog's largest
        // offered shapes are 3x3 and 1x9 / 9x1, and a stray coordinate like
        // {row = 9, col = 9} must not carve a 100-pane grid.
        if u64::from(rows) * u64::from(cols) > 9 {
            return Err(format!(
                "member positions span a {rows}x{cols} pane grid ({} panes); the grid is capped at 9 panes",
                u64::from(rows) * u64::from(cols)
            ));
        }
    }
    // The submit-encoding agent is not a stored field: it is DERIVED
    // from each member's command (+ a `CHAN_AGENT` env override) at use time,
    // so there is nothing to validate here. An unrecognized command simply
    // resolves to a shell member (no chord). See `member_agent`.
    Ok(())
}

/// The pane grid a positioned config asks for: `(rows, cols)` derived from
/// the members' maximum coordinates, or `None` when no member is positioned
/// (tabs mode). Derived, not stored: the config carries only per-member
/// coordinates, and the SPA reconstructs the same shape (`realEstateFromWire`).
pub(crate) fn team_grid_shape(config: &TeamConfig) -> Option<(u32, u32)> {
    config
        .members
        .iter()
        .filter_map(|m| m.position)
        .fold(None, |shape, p| {
            let (rows, cols) = shape.unwrap_or((0, 0));
            Some((
                rows.max(p.row.saturating_add(1)),
                cols.max(p.col.saturating_add(1)),
            ))
        })
}

/// The submit-encoding agent a member's terminal uses, derived from its
/// spawn command and an optional `CHAN_AGENT` env override. This is the
/// single source of truth (`chan_shell::SubmitAgent::derive`, mirrored by
/// `agentForMember` in the SPA). `None` is a shell member with no submit
/// chord. Returns the lower-case agent name for the roster/script text.
fn member_agent(m: &Member) -> Option<&'static str> {
    chan_shell::SubmitAgent::derive(&m.command, m.env.get("CHAN_AGENT").map(String::as_str))
        .map(chan_shell::SubmitAgent::name)
}

/// The submit chord a member's agent reads as "submit this buffer", as a
/// human-readable escape literal for the bootstrap poke note. Mirrors the
/// shared submit map (`chan_shell::apply_submit_chord` / submitMode.ts;
/// the chord is the agent's DEFAULT template, overridable at runtime):
/// claude uses the xterm
/// modifyOtherKeys Cmd+Enter CSI; gemini submits on a bare CR; agy, codex,
/// kimi, muse, and opencode use bracketed paste followed by CR in one write
/// (codex coalesces a single `text + CR` write into a paste burst whose
/// trailing CR never submits), so a bare CR alone does NOT submit codex.
fn submit_chord_literal(agent: Option<&str>) -> &'static str {
    match agent {
        // These agents take bracketed paste before the CR.
        Some("agy" | "codex" | "kimi" | "muse" | "opencode") => "bracketed-paste + \\r",
        Some("gemini") => "\\r",
        // claude is the default chord for any agent member; a shell member
        // (None) is not poked as an agent, so it falls through to the claude
        // literal only as a harmless default in the note.
        _ => "\\x1b[27;9;13~",
    }
}

/// `POST /api/team-config/read` - read `{dir}/config.toml`, parse +
/// validate it. 400 on missing file / invalid TOML / failed
/// validation so the Load flow surfaces the message inline.
pub async fn api_team_config_read(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<ReadTeamConfigPayload>,
) -> Response {
    let dir = match require_relative_dir(&payload.dir) {
        Ok(d) => d,
        Err(msg) => return err(StatusCode::BAD_REQUEST, msg),
    };
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking("read team config", move || {
        read_team_config(&dir, |rel| view.read_text(rel))
    })
    .await;
    match result {
        Ok(Ok(config)) => Json(config).into_response(),
        Ok(Err(msg)) => err(StatusCode::BAD_REQUEST, msg),
        Err(failed) => failed.into_response(),
    }
}

/// `POST /api/team-config/write` - validate, then write the `{dir}/` tree,
/// `config.toml` and the regenerated `bootstrap.md` (or, with
/// `keep_bootstrap`, only a missing one) under one admission of the tenant's
/// path gate ([`write_team`]). `keep_config` also preserves an existing
/// config.toml. An optional `?w=` names the requesting window in the
/// self-write note of each file the write puts on the disk through the
/// facade: the watcher's create or rename event for that file carries the
/// window, and a modify event under the note is dropped. With no `?w=` the
/// note names no window and every event under it is dropped, as is every
/// event of a file written through its session, which the session's flush
/// notes with no window. A draft or filesystem identity, in the query or in
/// the body, is refused as the file routes refuse one, before anything is
/// looked at.
/// 200 `{}` on success; 400 on bad dir / failed validation / a facade
/// failure; the gate's, a session's or the freeze's own status otherwise.
pub async fn api_team_config_write(
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    Json(payload): Json<WriteTeamConfigPayload>,
) -> Response {
    if window.refuses_workspace_identity() || payload.refuses_workspace_identity() {
        return err(StatusCode::BAD_REQUEST, WORKSPACE_IDENTITY_ONLY.into());
    }
    let dir = match require_relative_dir(&payload.dir) {
        Ok(d) => d,
        Err(msg) => return err(StatusCode::BAD_REQUEST, msg),
    };
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    let write = TeamWrite {
        dir,
        config: payload.config,
        brief: payload.brief_content,
        keep_config: payload.keep_config,
        keep_bootstrap: payload.keep_bootstrap,
    };
    let window = window.window().map(str::to_owned);
    match write_team(state, workspace, write, window).await {
        Ok(_) => Json(serde_json::json!({})).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

/// The team config of `dir`, parsed and validated: `read` is handed the
/// config's workspace-relative path and answers the file's text.
pub(crate) fn read_team_config(
    dir: &str,
    read: impl FnOnce(&str) -> chan_workspace::Result<String>,
) -> Result<TeamConfig, String> {
    let rel = format!("{dir}/config.toml");
    let text = read(&rel).map_err(|e| format!("cannot read {rel}: {e}"))?;
    let mut config = toml::from_str::<TeamConfig>(&text)
        .map_err(|e| format!("invalid team config at {rel}: {e}"))?;
    restate_saved_tab_names(&mut config, &rel);
    validate_team_config(&config)?;
    Ok(config)
}

/// Replace each member's `CHAN_TAB_NAME` that does not restate its handle
/// with the handle, warning for each one replaced. This lets the dialog load
/// the team without exposing a field set at spawn for editing. The write and
/// spawn still refuse mismatches. An edited Load or New writes the corrected
/// value; an unchanged Load preserves the saved file.
fn restate_saved_tab_names(config: &mut TeamConfig, rel: &str) {
    use chan_library::terminal_sessions::{chan_overrides_spawn_env, is_chan_spawn_env_key};
    for member in &mut config.members {
        let handle = member.handle.clone();
        for (key, value) in member.env.iter_mut() {
            // The one key chan sets that a restated handle may carry,
            // matched as the child's environment matches keys.
            let tab_name_key = is_chan_spawn_env_key(key)
                && !chan_overrides_spawn_env(key, &handle, Some(&handle));
            if !tab_name_key {
                continue;
            }
            // Compared as the spawn's validator compares it.
            let entry = std::collections::BTreeMap::from([(key.clone(), value.clone())]);
            if crate::routes::validate_terminal_env(&entry, Some(&handle)).is_ok() {
                continue;
            }
            tracing::warn!(
                file = rel,
                member = %handle,
                saved = %value,
                "a saved team member's CHAN_TAB_NAME is not its handle; reading it as the handle"
            );
            *value = handle.clone();
        }
    }
}

/// The file routes' answer to a draft or filesystem identity on a workspace
/// mutation, which this route answers too.
const WORKSPACE_IDENTITY_ONLY: &str =
    "draft and filesystem identities cannot be used through this workspace mutation";

/// What the write's task and its jobs are named where one does not return,
/// and what its frozen answer says was not applied.
const TEAM_WRITE: &str = "team config write";

/// The folders a team directory holds beside its two files.
const SUBFOLDERS: [&str; 3] = ["tasks", "journals", "followups"];

/// One team config write, checked by its caller: the trimmed relative
/// directory ([`require_relative_dir`]), the config, the brief folded into
/// `bootstrap.md`, and for each of the two files whether an existing one is
/// kept as it is.
pub(crate) struct TeamWrite {
    pub(crate) dir: String,
    pub(crate) config: TeamConfig,
    pub(crate) brief: Option<String>,
    pub(crate) keep_config: bool,
    pub(crate) keep_bootstrap: bool,
}

/// Why a team config write refused: the HTTP answer, and the sentence the
/// control socket reports, which is that answer's `error`.
#[derive(Debug)]
pub(crate) struct TeamRefusal {
    message: String,
    response: Box<Response>,
}

impl TeamRefusal {
    /// 400 with `message`: the directory's, the validation's and the
    /// facade's refusals.
    fn bad_request(message: String) -> Self {
        let response = err(StatusCode::BAD_REQUEST, message.clone());
        Self {
            message,
            response: Box::new(response),
        }
    }

    /// An answer for the whole write, as the gate, the freeze or a failed
    /// task built it, in its own words.
    async fn whole(response: Response) -> Self {
        let (parts, bytes, body) = json_answer(response).await;
        let message = said(&body, parts.status);
        let response = Response::from_parts(parts, axum::body::Body::from(bytes));
        Self {
            message,
            response: Box::new(response),
        }
    }

    /// An answer for one file, as a session, the gate or the facade's error
    /// mapping built it: its status, code, other fields and headers are
    /// kept, and its `error` names the file, and `written`, the config that
    /// landed before it.
    async fn of_file(response: Response, rel: &str, written: Option<&str>) -> Self {
        let (mut parts, _, mut body) = json_answer(response).await;
        let message = format!(
            "cannot write {rel}: {}{}",
            said(&body, parts.status),
            written_note(written)
        );
        body.insert("error".into(), message.clone().into());
        // The body's length changed with its sentence.
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        let body = serde_json::Value::Object(body).to_string();
        let response = Response::from_parts(parts, axum::body::Body::from(body));
        Self {
            message,
            response: Box::new(response),
        }
    }

    /// The sentence a control request answers.
    pub(crate) fn into_message(self) -> String {
        self.message
    }
}

impl IntoResponse for TeamRefusal {
    fn into_response(self) -> Response {
        *self.response
    }
}

/// An answer's parts, its body as sent, and that body's JSON object, empty
/// where the body is not one.
async fn json_answer(
    response: Response,
) -> (
    axum::http::response::Parts,
    axum::body::Bytes,
    serde_json::Map<String, serde_json::Value>,
) {
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let body = match serde_json::from_slice(&bytes) {
        Ok(serde_json::Value::Object(body)) => body,
        _ => serde_json::Map::new(),
    };
    (parts, bytes, body)
}

/// The sentence of an answer's body, or its status where the body has none.
fn said(body: &serde_json::Map<String, serde_json::Value>, status: StatusCode) -> String {
    body.get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| status.to_string())
}

/// What a refusal of `bootstrap.md` adds once `config.toml` landed: the
/// write stops there with the config in place, and the caller is told so.
fn written_note(written: Option<&str>) -> String {
    written
        .map(|rel| format!(" ({rel} was written)"))
        .unwrap_or_default()
}

/// The folders a team config write needs, from one look
/// ([`team_folders`]).
#[derive(Clone, Debug, PartialEq, Eq)]
struct TeamFolders {
    /// The deepest folder that exists at or above the team directory: the
    /// directory itself once it exists, `""` for the root.
    existing: String,
    /// The folders the write makes, shallowest first: those missing above
    /// the team directory, the directory, then each missing subfolder.
    missing: Vec<String>,
}

impl TeamFolders {
    /// The exact keys the write holds beside its claims on the two files:
    /// `existing`'s, the root's where that is the root, and each folder it
    /// makes. A subfolder that exists is left unkeyed: a create under it
    /// takes turns on that key, and would wait on it for as long as a
    /// replacement through a session runs here.
    fn exact_keys(&self) -> Vec<String> {
        let parent = match self.existing.as_str() {
            "" => crate::path_gate::ROOT_KEY,
            existing => existing,
        };
        let mut keys = vec![parent.to_owned()];
        keys.extend(self.missing.iter().cloned());
        keys
    }

    /// Every folder that exists, below the root, that a team at `dir` is
    /// built on: each folder from the top down to `existing`, and each
    /// subfolder that is there. Spelled as the gate's keys are, `/` between
    /// components and no leading or trailing slash, which is how
    /// [`crate::state::ProvisionalFolders`] holds a streamed write's
    /// folders; the root is never one.
    fn existing_folders(&self, dir: &str) -> Vec<String> {
        let mut folders = Vec::new();
        if !self.existing.is_empty() {
            let mut above = String::new();
            for name in self.existing.split('/') {
                if !above.is_empty() {
                    above.push('/');
                }
                above.push_str(name);
                folders.push(above.clone());
            }
        }
        for sub in SUBFOLDERS {
            let folder = format!("{dir}/{sub}");
            if !self.missing.contains(&folder) {
                folders.push(folder);
            }
        }
        folders
    }
}

/// A folder the write cannot have, and why, boxed: a `ChanError` beside its
/// folder is too large to return by value on some targets.
type FolderError = Box<(String, ChanError)>;

/// Look at the folders a team at `dir` needs, making nothing: the folders
/// above `dir/config.toml`, then each subfolder through a name inside it,
/// since the look reads only the folders above its path. Anything on the
/// way that is not a folder is the error, naming the folder it stands in
/// for.
fn team_folders(workspace: &Workspace, dir: &str) -> Result<TeamFolders, FolderError> {
    let above = workspace
        .missing_folders(&format!("{dir}/config.toml"))
        .map_err(|error| Box::new((dir.to_owned(), error)))?;
    let mut missing = above.missing;
    for sub in SUBFOLDERS {
        let folder = format!("{dir}/{sub}");
        let looked = match workspace.missing_folders(&format!("{folder}/entry")) {
            Ok(looked) => looked,
            Err(error) => return Err(Box::new((folder, error))),
        };
        if looked.missing.last() == Some(&folder) {
            missing.push(folder);
        }
    }
    Ok(TeamFolders {
        existing: above.existing,
        missing,
    })
}

/// What has one of the two files' names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Absent,
    Regular,
    /// A folder, a symlink or a special file.
    Other,
}

fn file_kind(workspace: &Workspace, rel: &str) -> chan_workspace::Result<FileKind> {
    Ok(match workspace.classify_workspace_path(rel)? {
        WorkspacePath::Missing => FileKind::Absent,
        WorkspacePath::Regular(_) => FileKind::Regular,
        WorkspacePath::Directory(_) | WorkspacePath::Special(_) => FileKind::Other,
    })
}

/// 400 `cannot create {folder}: {error}`, for a folder the look or its
/// mkdir refused.
fn folder_refusal((folder, error): &(String, ChanError)) -> TeamRefusal {
    TeamRefusal::bad_request(format!("cannot create {folder}: {error}"))
}

/// Take back the folders a refused write made (`made`, shallowest first),
/// deepest first, each by the facade's owned removal
/// ([`Workspace::remove_owned_folder`]), which removes only the empty
/// folder its own mkdir made and never one that holds an entry. The folders
/// are a tree, the subfolders side by side in the team directory, so a
/// folder that is kept ends the take-back of the folders above it alone,
/// and only where something is still at its name: it holds an entry,
/// another entry has the name, or its removal failed. Every other folder is
/// tried, the ones above a folder another program already removed
/// included. A kept folder is logged with why, at warn where its look or
/// its removal failed and at debug otherwise.
fn take_back_team_folders(workspace: &Workspace, made: &[OwnedFolder]) {
    let mut held: Vec<&str> = Vec::new();
    for owned in made.iter().rev() {
        let folder = owned.path();
        if held
            .iter()
            .any(|kept| crate::path_gate::under(kept, folder))
        {
            continue;
        }
        let FolderRemoval::Kept(why) = workspace.remove_owned_folder(owned) else {
            continue;
        };
        match &why {
            FolderKept::Failed(error) => tracing::warn!(
                path = folder,
                %error,
                "a refused team config write kept a folder it made: its removal failed"
            ),
            why => tracing::debug!(
                path = folder,
                reason = ?why,
                "a refused team config write kept a folder it made"
            ),
        }
        // A folder that is gone leaves nothing in the folder above it.
        if !matches!(why, FolderKept::Gone) {
            held.push(folder);
        }
    }
}

/// One of the two files a team config write writes.
struct TeamFile {
    rel: String,
    text: String,
    /// Keep a regular file that has the name, and create one only where
    /// nothing does.
    keep: bool,
    /// For `config.toml`, the config `text` serializes, which a session's
    /// merge of a replaced text must parse as ([`merged_config_check`]).
    config: Option<TeamConfig>,
}

/// A check of the text a session merges a replaced `config.toml` into
/// ([`replace_held_validated`]): true only where that text parses as
/// `expected`, the validated config the write was asked for and generated
/// `bootstrap.md` from, field for field. Whatever the parse reads the same
/// passes: a comment, a layout, another order of the keys, a key
/// `TeamConfig` does not name (the parse ignores unknown keys), and a key
/// left out whose default is the value asked for. A merge that drops,
/// changes or breaks a field is refused as stale. It reads no file, takes
/// no lock and waits for nothing, and its time is bounded by the length of
/// the text.
fn merged_config_check(expected: TeamConfig) -> Box<MergedCheck> {
    Box::new(move |merged: &str| {
        toml::from_str::<TeamConfig>(merged).is_ok_and(|parsed| parsed == expected)
    })
}

/// Why one of the two files was not written.
enum Unwritten {
    /// The answer of what refused it: a session, the gate, the freeze, or
    /// the facade's error as the file routes answer it. Its sentence is
    /// rebuilt to name the file.
    Answer(Box<Response>),
    /// The facade refused the write or the create: 400 naming the file.
    Facade(ChanError),
    /// The facade's write or create failed once its file may have taken the
    /// name ([`Published::Unknown`]): 400 naming the file and saying so.
    MaybeWritten(ChanError),
    /// A kept file's name holds something that is not a regular file.
    NotRegular,
}

/// A file's refusal, and whether its write may have applied all the same.
struct FileRefusal {
    why: Unwritten,
    /// A session that holds the text with its file not known to, a facade
    /// write that may have put the file, or a task that did not return: the
    /// write counts as landed, so no folder is taken back from under it.
    may_have_applied: bool,
}

impl FileRefusal {
    /// A refusal that applied nothing.
    fn unapplied(why: Unwritten) -> Self {
        Self {
            why,
            may_have_applied: false,
        }
    }

    fn answer(response: Response) -> Self {
        Self::unapplied(Unwritten::Answer(Box::new(response)))
    }

    /// The facade's failure to put a file: one that left nothing of it at
    /// the name ([`Published::No`]) applied nothing, and one after which the
    /// name may hold it ([`Published::Unknown`]) counts as landed and says
    /// so.
    fn facade(failure: WriteFailure) -> Self {
        match failure.published {
            Published::No => Self::unapplied(Unwritten::Facade(failure.error)),
            Published::Unknown => Self {
                why: Unwritten::MaybeWritten(failure.error),
                may_have_applied: true,
            },
        }
    }
}

/// What holds the name of a replaced file that no session took the text
/// for ([`HeldReplace`]).
enum Holder {
    /// No session and no history.
    Nothing,
    /// A removed session or a history, at a name the look found no file
    /// at.
    Unsettled,
}

/// Write a team's directory tree, `config.toml` and `bootstrap.md` as one
/// operation of the tenant's path gate, the one entry of the route and of
/// `cs terminal team new`. `window` is the requesting window, which the
/// self-write note of each file put on the disk here names
/// ([`FileWrites::publish`]); a file written through its session is noted by
/// the session, with no window. A written team answers its directory in the
/// one spelling the write keys, writes and names it by.
///
/// The work runs to its end as a task of its own: a caller dropped
/// meanwhile, a closed request or control socket, drops only its wait, never
/// half a batch. A task that did not return answers 500.
pub(crate) async fn write_team(
    state: Arc<AppState>,
    workspace: Arc<Workspace>,
    write: TeamWrite,
    window: Option<String>,
) -> Result<String, TeamRefusal> {
    let batch = write_team_batch(state, workspace, write, window);
    match crate::routes::run_to_end(TEAM_WRITE, batch).await {
        Ok(ended) => ended,
        Err(failed) => Err(TeamRefusal::whole(failed.into_response()).await),
    }
}

/// [`write_team`]'s work, on a task of the runtime: every look at the disk,
/// mkdir, write and take-back is a job of the blocking pool that holds a
/// share of the lease, and the gate and the sessions are awaited from here.
///
/// Before the admission, with nothing held: the config is validated and the
/// two texts made, the folders are looked at ([`team_folders`]), and each
/// file that is replaced has its document looked up
/// ([`document_writer`]), which loads a stored history and keeps its
/// session pinned to the end. A claim would refuse that load, so it comes
/// first, and it admits its own path, so it holds nothing by the time the
/// write is admitted.
///
/// The admission claims the two files and holds beside them, by their exact
/// keys, the folders the write makes and the one it makes them in
/// ([`TeamFolders::exact_keys`]). Under it the folders are looked at again:
/// a different answer lets everything go and plans again from it, once, and
/// a second answers 503 `path_busy`; the admission after a changed plan
/// ends at the first one's deadline. A look that matches is still refused,
/// 503 `path_busy` with nothing made, where a folder it found that the team
/// is built on ([`TeamFolders::existing_folders`]) is one a streamed write
/// made and may still take back, or where any such write let its folders go
/// since just before the look ([`crate::state::ProvisionalFolders`]): an
/// existing subfolder is not keyed, so the team is never built on a folder
/// that may yet go.
///
/// Then, unless a close of the editors is under way, the missing folders
/// are made, each by one exclusive mkdir, and `config.toml` and then
/// `bootstrap.md` are written ([`FileWrites::write`]). The first refusal
/// ends the write. One that comes before either file landed takes back the
/// folders this write made ([`take_back_team_folders`]); once `config.toml`
/// landed it stays, with every folder, and a refusal of `bootstrap.md` says
/// so.
async fn write_team_batch(
    state: Arc<AppState>,
    workspace: Arc<Workspace>,
    write: TeamWrite,
    window: Option<String>,
) -> Result<String, TeamRefusal> {
    let TeamWrite {
        dir: named,
        config,
        brief,
        keep_config,
        keep_bootstrap,
    } = write;
    validate_team_config(&config).map_err(TeamRefusal::bad_request)?;
    let toml_text = toml::to_string_pretty(&config).map_err(|error| {
        TeamRefusal::bad_request(format!("cannot serialize team config: {error}"))
    })?;
    // The keys, the facade's calls, the notes and every path the bootstrap
    // and the answers name take the one spelling the gate keys on.
    let dir = session_path(&named)
        .map_err(|error| TeamRefusal::bad_request(format!("cannot create {named}: {error}")))?;
    let config_file = TeamFile {
        rel: format!("{dir}/config.toml"),
        text: toml_text,
        keep: keep_config,
        config: Some(config.clone()),
    };
    let bootstrap_file = TeamFile {
        rel: format!("{dir}/bootstrap.md"),
        text: generate_bootstrap_md(&dir, &config, brief.as_deref()),
        keep: keep_bootstrap,
        config: None,
    };

    let looked = run_blocking(TEAM_WRITE, {
        let (workspace, dir) = (Arc::clone(&workspace), dir.clone());
        move || team_folders(&workspace, &dir)
    })
    .await;
    let mut folders = match looked {
        Ok(Ok(folders)) => folders,
        Ok(Err(refused)) => return Err(folder_refusal(&refused)),
        Err(failed) => return Err(TeamRefusal::whole(failed.into_response()).await),
    };

    let mut config_doc = None;
    let mut bootstrap_doc = None;
    for (file, doc) in [
        (&config_file, &mut config_doc),
        (&bootstrap_file, &mut bootstrap_doc),
    ] {
        if !file.keep {
            *doc = match document_writer(&state, &workspace, &file.rel, true).await {
                Ok(loaded) => loaded,
                Err(refused) => return Err(TeamRefusal::of_file(refused, &file.rel, None).await),
            };
        }
    }

    let claims = [config_file.rel.clone(), bootstrap_file.rel.clone()];
    // Once the plan changed: the first admission's deadline, which the
    // next shares.
    let mut cutoff = None;
    let mut replanned = false;
    let (paths, config_kind, bootstrap_kind) = loop {
        #[cfg(test)]
        write_step::run(workspace.root(), &dir, write_step::At::Plan).await;
        let start = tokio::time::Instant::now();
        let admitted = state
            .admit_mutation(
                &workspace,
                crate::path_gate::Op::Create,
                &claims,
                &folders.exact_keys(),
                cutoff,
            )
            .await;
        let paths = match admitted {
            Ok(paths) => paths,
            Err(crate::path_gate::Refused::Busy) => {
                return Err(TeamRefusal::whole(path_busy_response()).await)
            }
            Err(crate::path_gate::Refused::Failed(error)) => {
                return Err(TeamRefusal::whole(err_from(&error)).await)
            }
        };
        // Taken before the look: a hold of a streamed write's folders let go
        // from here on may have taken back a folder the look finds.
        let provisional = state.provisional_folders.mark();
        let looked = run_blocking(TEAM_WRITE, {
            let (workspace, dir, cover) =
                (Arc::clone(&workspace), dir.clone(), paths.lease.share());
            let (config_rel, bootstrap_rel) = (config_file.rel.clone(), bootstrap_file.rel.clone());
            move || {
                let _cover = cover;
                let looked = team_folders(&workspace, &dir).map(|folders| {
                    (
                        folders,
                        file_kind(&workspace, &config_rel),
                        file_kind(&workspace, &bootstrap_rel),
                    )
                });
                #[cfg(test)]
                write_step::run_now(workspace.root(), &dir, write_step::At::Looked);
                looked
            }
        })
        .await;
        let (again, config_kind, bootstrap_kind) = match looked {
            Ok(Ok(looked)) => looked,
            Ok(Err(refused)) => return Err(folder_refusal(&refused)),
            Err(failed) => return Err(TeamRefusal::whole(failed.into_response()).await),
        };
        if again == folders {
            let built_on = again.existing_folders(&dir);
            if !state
                .provisional_folders
                .settled_since(provisional, &built_on)
            {
                return Err(TeamRefusal::whole(path_busy_response()).await);
            }
            break (paths, config_kind, bootstrap_kind);
        }
        drop(paths);
        if replanned {
            return Err(TeamRefusal::whole(path_busy_response()).await);
        }
        replanned = true;
        cutoff.get_or_insert(start + crate::path_gate::ADMISSION_WAIT);
        folders = again;
    };

    #[cfg(test)]
    write_step::run(workspace.root(), &dir, write_step::At::Admitted).await;
    if editors_closing(&state) {
        return Err(TeamRefusal::whole(editors_frozen_response(TEAM_WRITE)).await);
    }
    let made = run_blocking(TEAM_WRITE, {
        let (state, workspace, cover) = (
            Arc::clone(&state),
            Arc::clone(&workspace),
            paths.lease.share(),
        );
        let missing = folders.missing;
        #[cfg(test)]
        let dir = dir.clone();
        move || {
            let _cover = cover;
            #[cfg(test)]
            write_step::run_now(workspace.root(), &dir, write_step::At::Folders);
            if editors_closing(&state) {
                return None;
            }
            let mut made = Vec::new();
            for folder in &missing {
                let one = std::slice::from_ref(folder);
                if let Err(error) = make_folders(&workspace, one, &mut made) {
                    take_back_team_folders(&workspace, &made);
                    return Some(Err(Box::new((folder.clone(), error))));
                }
            }
            Some(Ok(made))
        }
    })
    .await;
    let made = match made {
        Ok(Some(Ok(made))) => made,
        Ok(Some(Err(refused))) => return Err(folder_refusal(&refused)),
        Ok(None) => return Err(TeamRefusal::whole(editors_frozen_response(TEAM_WRITE)).await),
        Err(failed) => return Err(TeamRefusal::whole(failed.into_response()).await),
    };

    let writes = FileWrites {
        state: &state,
        workspace: &workspace,
        lease: &paths.lease,
        window: window.as_deref(),
    };
    let config_landed = match writes
        .write(&config_file, &config_kind, &mut config_doc)
        .await
    {
        Ok(landed) => landed,
        Err(refusal) => return Err(writes.refuse(&config_file, refusal, None, made).await),
    };
    if let Err(refusal) = writes
        .write(&bootstrap_file, &bootstrap_kind, &mut bootstrap_doc)
        .await
    {
        let written = config_landed.then_some(config_file.rel.as_str());
        return Err(writes.refuse(&bootstrap_file, refusal, written, made).await);
    }
    Ok(dir)
}

/// The two files' writes of one team config write, under its admission.
struct FileWrites<'a> {
    state: &'a Arc<AppState>,
    workspace: &'a Arc<Workspace>,
    lease: &'a crate::path_gate::Lease,
    window: Option<&'a str>,
}

impl FileWrites<'_> {
    /// Write `file` and say whether it landed: `false` for a kept file.
    /// `looked` is what the look under the lease found at its name, which a
    /// replacement goes by; a kept file's name is looked at when its turn
    /// comes.
    async fn write(
        &self,
        file: &TeamFile,
        looked: &chan_workspace::Result<FileKind>,
        doc: &mut Option<DocWriter>,
    ) -> Result<bool, FileRefusal> {
        if file.keep {
            self.create_or_keep(file).await
        } else {
            self.replace(file, looked, doc).await.map(|()| true)
        }
    }

    /// Replace `file`'s text. Its session is asked first, whatever the look
    /// saw ([`replace_held`]): a session can hold unsaved text at a name
    /// with no file, a page's new document or one whose file another
    /// program removed, and a write that went by the look alone would
    /// create the file over it. `config.toml`'s session is asked with a
    /// check of the text it merges the write into
    /// ([`replace_held_validated`], [`merged_config_check`]), whose refusal
    /// is the session's 409 `write_conflict`, with nothing applied.
    ///
    /// A live session takes the text and notes its own write; any other end
    /// of it is the refusal. A path nothing holds is written here, after
    /// its name is proved free where the look found none. A path whose
    /// removed session or gone history is unsettled is settled by that same
    /// proof where the look found no file, once the lookup's pin on the
    /// session is let go, and is refused where a file is there, at the look
    /// or by the time of the proof ([`Self::prepare`]): a retry's lookup
    /// loads a stored history, and a removed session over a present file is
    /// the reaper's to settle.
    async fn replace(
        &self,
        file: &TeamFile,
        looked: &chan_workspace::Result<FileKind>,
        doc: &mut Option<DocWriter>,
    ) -> Result<(), FileRefusal> {
        let rel = file.rel.as_str();
        let replaced = match &file.config {
            Some(config) => {
                let check = merged_config_check(config.clone());
                replace_held_validated(
                    self.state,
                    self.workspace,
                    self.lease,
                    rel,
                    &file.text,
                    check,
                )
                .await
            }
            None => replace_held(self.state, self.workspace, self.lease, rel, &file.text).await,
        };
        let holder = match replaced {
            HeldReplace::NoSession => Holder::Nothing,
            HeldReplace::Unsettled if matches!(looked, Ok(FileKind::Absent)) => {
                drop(doc.take());
                Holder::Unsettled
            }
            ended => {
                let may_have_applied = matches!(
                    ended,
                    HeldReplace::Session(
                        SessionWrite::Unflushed { .. } | SessionWrite::Unrecorded { .. }
                    ) | HeldReplace::Failed(_)
                );
                return match ended.refusal() {
                    None => Ok(()),
                    Some(response) => Err(FileRefusal {
                        why: Unwritten::Answer(Box::new(response)),
                        may_have_applied,
                    }),
                };
            }
        };
        match looked {
            Ok(FileKind::Absent) => self.prepare(rel, holder).await?,
            Ok(FileKind::Regular | FileKind::Other) => {}
            Err(error) => return Err(FileRefusal::answer(err_from(error))),
        }
        let (name, text) = (file.rel.clone(), file.text.clone());
        self.publish(rel, move |workspace| {
            workspace.write_text_reported(&name, &text)
        })
        .await?
        .map_err(FileRefusal::facade)
    }

    /// Create `file` where nothing has its name and keep a regular file
    /// that has it, with no session asked: a kept file's session is never
    /// written through or evicted. The name is looked at here, at the
    /// file's turn, since another program may have changed what has it
    /// while the folders were made and the file before it written. The
    /// create is exclusive and makes no folder, so a file another program
    /// puts at the name before it lands is kept too. Anything else at the
    /// name is refused, since keeping it would leave the team without the
    /// file.
    async fn create_or_keep(&self, file: &TeamFile) -> Result<bool, FileRefusal> {
        let rel = file.rel.as_str();
        match self.look(rel).await? {
            FileKind::Regular => return Ok(false),
            FileKind::Other => return Err(FileRefusal::unapplied(Unwritten::NotRegular)),
            FileKind::Absent => {}
        }
        match self.prove_free(rel).await? {
            Ok(()) => {
                let (name, text) = (file.rel.clone(), file.text.clone());
                let created = self
                    .publish(rel, move |workspace| {
                        workspace.create_file_in_existing_reported(&name, &text)
                    })
                    .await?;
                match created {
                    Ok(()) => return Ok(true),
                    // A taken name exposed nothing: the late file is looked
                    // at below.
                    Err(WriteFailure {
                        error: ChanError::PathAlreadyExists(_),
                        ..
                    }) => {}
                    Err(failure) => return Err(FileRefusal::facade(failure)),
                }
            }
            Err(ChanError::PathAlreadyExists(_)) => {}
            Err(error) => return Err(FileRefusal::answer(err_from(&error))),
        }
        // Something took the name since the look: it is kept as it is,
        // never replaced.
        match self.look(rel).await? {
            FileKind::Regular => Ok(false),
            FileKind::Absent | FileKind::Other => {
                Err(FileRefusal::unapplied(Unwritten::NotRegular))
            }
        }
    }

    /// What has `rel`'s name now, by a look under the lease. A look that
    /// failed is the refusal, as the file routes answer its error, and so
    /// is a job that did not return.
    async fn look(&self, rel: &str) -> Result<FileKind, FileRefusal> {
        let looked = run_blocking(TEAM_WRITE, {
            let (workspace, rel, cover) = (
                Arc::clone(self.workspace),
                rel.to_owned(),
                self.lease.share(),
            );
            move || {
                let _cover = cover;
                file_kind(&workspace, &rel)
            }
        })
        .await;
        match looked {
            Ok(Ok(kind)) => Ok(kind),
            Ok(Err(error)) => Err(FileRefusal::answer(err_from(&error))),
            Err(failed) => Err(FileRefusal::answer(failed.into_response())),
        }
    }

    /// Prove the name of a replaced file free where the look found no file
    /// there ([`Self::prove_free`]), `holder` being what holds it. A file
    /// found there after all is an ungated program's, and the proof stops
    /// at it with nothing evicted or retired. Where nothing held the name,
    /// nothing can attach to the file while the claim is held, so the write
    /// goes on over it. Where the name is unsettled, a write over the file
    /// would leave the removed session registered, or the history stored,
    /// beside text neither has seen: the refusal is 503 `path_busy`, as for
    /// an unsettled name the look found a file at.
    async fn prepare(&self, rel: &str, holder: Holder) -> Result<(), FileRefusal> {
        match self.prove_free(rel).await? {
            Ok(()) => Ok(()),
            Err(ChanError::PathAlreadyExists(_)) => match holder {
                Holder::Nothing => Ok(()),
                Holder::Unsettled => Err(FileRefusal::answer(path_busy_response())),
            },
            Err(error) => Err(FileRefusal::answer(err_from(&error))),
        }
    }

    /// Prove `rel`'s name free for a file about to be put there
    /// ([`crate::path_gate::doc_sessions::DocRegistry::prepare_destination`]), and
    /// answer what the proof said: `PathAlreadyExists` where a file has the
    /// name, with nothing else done. Under the proof a live session whose
    /// file is gone is turned removed and evicted, or conflicted where it
    /// holds unsaved text, a removed session is evicted, and a history
    /// whose file is gone is retired, none of which a refusal after it
    /// takes back. So a close of the editors under way is looked at before
    /// it and is the refusal, with no session or history touched. The proof
    /// looks at the close again before each of those changes: a close that
    /// begins once the proof is under way and is found by one of those looks
    /// ends the proof there ([`Destination::Frozen`]) and is the same
    /// refusal, with what the proof did before that look standing. One that
    /// begins after the proof's last look, while it evicts a session or
    /// retires a history, is not seen by the proof, which answers the name
    /// free; the look of the job that puts the file finds it
    /// ([`Self::publish`]), the same refusal with the eviction or the
    /// retirement done.
    async fn prove_free(&self, rel: &str) -> Result<chan_workspace::Result<()>, FileRefusal> {
        #[cfg(test)]
        write_step::run(self.workspace.root(), rel, write_step::At::Prepare).await;
        // The proof reads only the documents' close, so this look is what
        // sees a close of the drawings or the tenant's stop before any
        // session or history is changed.
        if editors_closing(self.state) {
            return Err(FileRefusal::answer(editors_frozen_response("write")));
        }
        #[cfg(test)]
        write_step::run(self.workspace.root(), rel, write_step::At::Proof).await;
        match self
            .state
            .doc_sessions
            .prepare_destination(rel, self.workspace, self.lease)
            .await
        {
            Ok(Destination::Ready) => Ok(Ok(())),
            Ok(Destination::Occupied) => Ok(Err(
                crate::path_gate::doc_sessions::DocRegistry::removal_unsettled(),
            )),
            Ok(Destination::Frozen) => Err(FileRefusal::answer(editors_frozen_response("write"))),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Put `rel`'s file on the disk by `put`, a call of the facade that says
    /// on failure whether the file may have taken the name, as a job of the
    /// blocking pool that holds a share of the lease, and answer what the
    /// facade said. The requesting window's self-write note is
    /// taken before the job, so the watcher's echo finds it, and withdrawn
    /// unless the job returned Ok: left in place it would hide another
    /// program's change to the path. A close of the editors under way by
    /// the time the job runs is the refusal, with nothing put.
    async fn publish(
        &self,
        rel: &str,
        put: impl FnOnce(&Workspace) -> Result<(), WriteFailure> + Send + 'static,
    ) -> Result<Result<(), WriteFailure>, FileRefusal> {
        let reservation = self.state.self_writes.reserve_from(rel, self.window);
        let job = {
            let (state, workspace, cover) = (
                Arc::clone(self.state),
                Arc::clone(self.workspace),
                self.lease.share(),
            );
            #[cfg(test)]
            let rel = rel.to_owned();
            move || {
                let _cover = cover;
                #[cfg(test)]
                crate::path_gate::collab_sessions::worked_on::note(&rel);
                #[cfg(test)]
                write_step::run_now(workspace.root(), &rel, write_step::At::Publish);
                if editors_closing(&state) {
                    return None;
                }
                Some(put(workspace.as_ref()))
            }
        };
        let put = run_blocking(TEAM_WRITE, job).await;
        if !matches!(put, Ok(Some(Ok(())))) {
            self.state.self_writes.cancel(reservation);
        }
        match put {
            Ok(Some(put)) => Ok(put),
            Ok(None) => Err(FileRefusal::answer(editors_frozen_response("write"))),
            // A job that did not return says nothing of how far it got.
            Err(failed) => Err(FileRefusal {
                why: Unwritten::Answer(Box::new(failed.into_response())),
                may_have_applied: true,
            }),
        }
    }

    /// The write's answer to `file`'s refusal, which ends it. `written` is
    /// the config that landed before it. Where neither file landed, the
    /// folders this write made (`made`, shallowest first) are taken back,
    /// only those and only while empty.
    async fn refuse(
        &self,
        file: &TeamFile,
        refusal: FileRefusal,
        written: Option<&str>,
        made: Vec<OwnedFolder>,
    ) -> TeamRefusal {
        if written.is_none() && !refusal.may_have_applied && !made.is_empty() {
            let taken_back = run_blocking(TEAM_WRITE, {
                let (workspace, cover) = (Arc::clone(self.workspace), self.lease.share());
                move || {
                    let _cover = cover;
                    take_back_team_folders(&workspace, &made);
                }
            })
            .await;
            if taken_back.is_err() {
                tracing::warn!(
                    path = %file.rel,
                    "a refused team config write kept its folders: the take-back did not return"
                );
            }
        }
        let rel = file.rel.as_str();
        match refusal.why {
            Unwritten::Answer(response) => TeamRefusal::of_file(*response, rel, written).await,
            Unwritten::Facade(error) => TeamRefusal::bad_request(format!(
                "cannot write {rel}: {error}{}",
                written_note(written)
            )),
            Unwritten::MaybeWritten(error) => TeamRefusal::bad_request(format!(
                "cannot write {rel}: {error} (file may have been written){}",
                written_note(written)
            )),
            Unwritten::NotRegular => TeamRefusal::bad_request(format!(
                "cannot preserve {rel}: path is not a regular file{}",
                written_note(written)
            )),
        }
    }
}

/// A test's step at one point of a team config write: it acts as another
/// program there (makes or removes a folder, raises a freeze), or holds the
/// write there until the test lets it go. Keyed by the workspace's root, the
/// team directory (a file's path at `At::Prepare`, `At::Proof` and
/// `At::Publish`) and the point; a step runs once, in the next write of that
/// directory to reach its point.
#[cfg(test)]
mod write_step {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    /// A point of the write.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(super) enum At {
        /// Before each admission, after the look that planned it.
        Plan,
        /// In the job that looks at the folders again under an admission,
        /// once it has looked.
        Looked,
        /// Admitted, the folders looked at again and found as planned,
        /// before the look at the editors' freeze.
        Admitted,
        /// In the job that makes the folders, before its look at the
        /// editors' freeze.
        Folders,
        /// Before the look at the editors' freeze that comes ahead of the
        /// proof that one of the two files' names is free. Keyed by the
        /// file's path.
        Prepare,
        /// After that look, before the proof. Keyed by the file's path.
        Proof,
        /// In the job that puts one of the two files, before its look at
        /// the editors' freeze. Keyed by the file's path.
        Publish,
    }

    type Step = Box<dyn FnOnce() + Send>;
    type Steps = HashMap<(PathBuf, String, At), Step>;

    static STEPS: LazyLock<Mutex<Steps>> = LazyLock::new(Default::default);

    pub(super) fn set(root: &Path, dir: &str, at: At, step: impl FnOnce() + Send + 'static) {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((root.to_owned(), dir.to_owned(), at), Box::new(step));
    }

    fn take(root: &Path, dir: &str, at: At) -> Option<Step> {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(root.to_owned(), dir.to_owned(), at))
    }

    /// Run the step on the calling thread, a job of the blocking pool's.
    pub(super) fn run_now(root: &Path, dir: &str, at: At) {
        if let Some(step) = take(root, dir, at) {
            step();
        }
    }

    /// Run the step on the blocking pool: it may wait for its test, which
    /// the runtime runs.
    pub(super) async fn run(root: &Path, dir: &str, at: At) {
        if let Some(step) = take(root, dir, at) {
            tokio::task::spawn_blocking(step)
                .await
                .expect("a team config write's step returns");
        }
    }
}

/// A team on disk for a test that reads one or starts from one: the tree,
/// `config.toml` and `bootstrap.md`, written straight through the facade
/// with no admission, no session asked and no self-write note. A fixture,
/// not a write path: a served tenant writes a team through [`write_team`].
#[cfg(test)]
pub(crate) fn write_team_fixture(
    workspace: &Workspace,
    dir: &str,
    config: &TeamConfig,
    brief: Option<&str>,
) -> Result<(), String> {
    validate_team_config(config)?;
    let toml_text =
        toml::to_string_pretty(config).map_err(|e| format!("cannot serialize team config: {e}"))?;
    for sub in
        std::iter::once(dir.to_string()).chain(SUBFOLDERS.iter().map(|sub| format!("{dir}/{sub}")))
    {
        workspace
            .create_dir(&sub)
            .map_err(|e| format!("cannot create {sub}: {e}"))?;
    }
    let config_rel = format!("{dir}/config.toml");
    workspace
        .write_text(&config_rel, &toml_text)
        .map_err(|e| format!("cannot write {config_rel}: {e}"))?;
    let bootstrap_rel = format!("{dir}/bootstrap.md");
    workspace
        .write_text(&bootstrap_rel, &generate_bootstrap_md(dir, config, brief))
        .map_err(|e| format!("cannot write {bootstrap_rel}: {e}"))
}

/// Generate the team-wide `bootstrap.md` process doc from `config`.
/// Tool-owned artifact, regenerated on every write that does not keep an
/// existing one (`keep_bootstrap`). ASCII only, no em dashes. `team_dir` is
/// the workspace-relative dir the team lives in.
/// Shared by the HTTP write path, the `cs terminal team` control-socket
/// handler, and the `--script` generator so there is one source of truth
/// for the bootstrap text (never a client-side regeneration).
pub(crate) fn generate_bootstrap_md(
    team_dir: &str,
    config: &TeamConfig,
    brief: Option<&str>,
) -> String {
    let team_name = &config.team_name;
    let host_handle = &config.host_handle;
    let host_name = &config.host_name;
    // Validation guarantees exactly one lead by the time a write
    // reaches here; fall back to the first member defensively so the
    // generator never panics on a hand-built config that skipped the
    // gate (e.g. a future direct caller).
    let lead = config
        .members
        .iter()
        .find(|m| m.is_lead)
        .or_else(|| config.members.first());
    let lead_handle = lead.map(|m| m.handle.as_str()).unwrap_or("@@Lead");

    let mut out = String::new();
    out.push_str(&format!("# {team_name} - team bootstrap\n\n"));
    out.push_str(&format!(
        "Generated for the {team_name} team. created_at: {}.\n\n",
        config.created_at
    ));

    out.push_str("## Who we are\n\n");
    out.push_str(&format!(
        "- Host: {host_handle} ({host_name}). The host sets scope and is the only\n  \
         one who acts outside the team; reach the host through {lead_handle}.\n"
    ));
    out.push_str(&format!(
        "- Lead: {lead_handle}. Distributes tasks, sequences the work, and\n  \
         aggregates requests for the host.\n\n"
    ));

    out.push_str("## Roster\n\n");
    out.push_str(&render_roster(config));
    out.push('\n');

    // The `--brief` file (or the dialog's brief field) folds in verbatim here,
    // after the Roster and before the generated process sections, so a round's
    // custom operating instructions survive a normal `new`/regenerate instead
    // of forcing the hand-author + `load` workaround. Outer whitespace is
    // trimmed so the section sits flush; an absent or blank brief emits
    // nothing (the boilerplate is augmented, never replaced).
    if let Some(brief) = brief {
        let brief = brief.trim();
        if !brief.is_empty() {
            out.push_str("## Brief\n\n");
            out.push_str(brief);
            out.push_str("\n\n");
        }
    }

    out.push_str("## How we work\n\n");
    out.push_str(&format!(
        "- Workers hold and wait for {lead_handle} to distribute tasks. Do not\n  \
         start until you are poked with your task path.\n"
    ));
    out.push_str(&format!(
        "- {lead_handle} cuts a task into {team_dir}/tasks/task-{{from}}-{{to}}-{{n}}.md\n  \
         (owned by the recipient, N is an atomic increment, append-only) and\n  \
         pokes the recipient.\n"
    ));
    out.push_str(&format!(
        "- On completion, cut a task back to {lead_handle} in the same place and\n  \
         format, then poke back.\n"
    ));
    out.push_str(&format!(
        "- Keep a running log in {team_dir}/journals/journal-{{your-name}}.md\n  \
         (owned by you, append-only).\n"
    ));
    out.push_str(&format!(
        "- Worker-to-host communication routes through {lead_handle} (see\n  \
         \"Reaching the host\" below); workers do not contact {host_handle} directly.\n\n"
    ));

    out.push_str("## Between tasks - drain your queue\n\n");
    out.push_str(
        "Pokes QUEUE in your terminal: `cs terminal write` feeds a per-tab FIFO\n\
         (bound 100). When you go idle (finish generating), consecutive\n\
         submitted pokes are delivered together in one chronological batch.\n\
         Read the entire batch before acting: later pokes may update or\n\
         supersede earlier ones. Rich Prompt and unsubmitted input stay\n\
         separate turns and form queue boundaries. There is no poll command -\n\
         the queue delivers to you.\n\n",
    );
    out.push_str(
        "Take real turn breaks to drain input when it is pending, or immediately\n\
         after a poke when a burst may still be arriving. This matters especially\n\
         for the lead, where every lane's pokes converge. At a safe checkpoint,\n\
         finish or park any active command, stop issuing tools, and yield/end the\n\
         turn so queued input can become the next prompt.\n\
         Do not simulate this with a sleep command.\n\
         The queue's idle signal is the silence of visible PTY output:\n\
         stdout/stderr postpones the drain, while a silent sleep may let bytes\n\
         enter the terminal without ending the active model turn that needs to\n\
         consume them.\n\n\
         When nothing is pending and your brief defines a next step, CONTINUE;\n\
         waiting on an empty queue is a stall, not discipline. Never end a turn\n\
         solely to wait for input that may not exist.\n\n",
    );
    out.push_str("BEFORE you start the next task:\n\n");
    out.push_str(
        "1. Drain your queue - process EVERY pending poke that has arrived\n\
        \x20  (read + act/ack each). Don't start new work while pokes are still\n\
        \x20  pending.\n\
         2. Use the pause to reconcile what you're doing against what peers now\n\
        \x20  expect - a queued poke may be a correction, a re-scope, a \"my work\n\
        \x20  landed at sha X\", or a HOLD. Reconcile FIRST.\n\n",
    );
    out.push_str(
        "(To read another member's terminal, use `cs terminal scrollback\n\
         --tab-name=<their-tab>`.)\n\n",
    );

    out.push_str("## Reaching the host\n\n");
    out.push_str(&format!(
        "{lead_handle} reaches {host_handle} with `cs terminal survey` (a blocking\n\
         overlay in the host's window) whenever possible - decisions, status\n\
         checks, smoke requests - not only when a decision is needed. Never use a\n\
         TUI / in-editor survey (AskUserQuestion), and never survey the host from\n\
         a worker: workers cut their question to {lead_handle} (a task, or folded\n\
         into the completion task). {lead_handle} consolidates the open questions,\n\
         keeps each survey focused (one decision, up to 4 options), and batches or\n\
         sequences several pending questions rather than firing many tiny ones:\n\n"
    ));
    out.push_str(&format!(
        "    cs terminal survey --tab-name={host_handle} --title '<topic>' \\\n\
        \x20       --option '<a>' --option '<b>' $'<question / context, markdown>'\n\n"
    ));
    out.push_str(&format!(
        "`--tab-name` must match a live tab the host's WINDOW owns. When\n\
         {host_handle} has no member tab of their own, target the lead's tab\n\
         (`--tab-name={lead_handle}`) or the team's tab group instead; the overlay\n\
         surfaces in the owning window either way.\n\n"
    ));
    out.push_str(&format!(
        "The overlay is keyboard-first for the host: {host_handle} picks an option\n\
         with 1..N (or a click), presses F to follow up (a promise to answer\n\
         later in a separate prompt), or X to dismiss (Escape or the Dismiss\n\
         button do the same). The reply routed back to {lead_handle} says which:\n\
         an answer, a follow-up, or a dismissal (see `cs terminal survey --help`\n\
         for the current flags).\n\n"
    ));
    out.push_str(&format!(
        "IMPORTANT: an [F] follow-up means {host_handle} will follow up later in\n\
         a separate prompt. It is \"more is coming\", NOT an answer and NOT a\n\
         dismissal: do not act on the surveyed question until that follow-up\n\
         arrives.\n\n"
    ));

    out.push_str("## The poke 1-liner\n\n");
    out.push_str(
        "Pokes are one-line pointers, not fat context. The context lives in the\n\
         task file you point to.\n\n",
    );
    out.push_str(
        "    cs terminal write --tab-name=<target> --submit=<target-agent> \\\n\
        \x20       $'poke from <me>: <1-line>; read <path>'\n\n",
    );
    out.push_str(
        "`--submit=<target-agent>` makes the poke SUBMIT instead of parking in the\n\
         compose box, and the agent you name is the chord that gets applied. The\n\
         server derives each target's own agent from its spawn command and\n\
         `CHAN_AGENT` spawn env (`CHAN_MODE` is read by nothing), but only to note\n\
         a disagreement in the ack; it never overrides you. Name the target's\n\
         agent correctly: a wrong name now delivers a wrong chord instead of being\n\
         corrected. `cs terminal list` shows each session's derived agent, and the\n\
         roster above records what each member runs:\n\n",
    );
    out.push_str(&render_poke_chords(config));
    out.push_str(
        "A shell member derives no agent of its own, so its trailing newline is\n\
         what submits. Naming an agent in --submit still encodes that agent's\n\
         chord for it, which is how you reach an agent someone started by hand\n\
         inside a shell session. Without --submit an agent poke parks unsubmitted\n\
         in the compose box.\n\n",
    );

    out.push_str("## Files\n\n");
    out.push_str(
        "- config.toml    the team config (you may hand-edit; revalidated on reload)\n\
         - bootstrap.md   this file (generated from config.toml)\n\
         - tasks/         task-{from}-{to}-{n}.md, owned by the recipient, append-only\n\
         - journals/      journal-{member}.md, owned by each member, append-only\n\
         - followups/     followup-{from}-{to}-{n}.md, owned by the recipient\n\n",
    );
    out.push_str(
        "Task and followup filenames use the bare name (handle without the @@),\n\
         e.g. tasks/task-Lead-Alice-1.md.\n",
    );

    out
}

/// The team's terminal group base: the explicit `tab_group`, else the team
/// name (matching the dialog's `defaultTabGroupFromPath` fallback intent).
/// Shared by the `--script` generator and the server-side spawner so both
/// agree on the base group; the spawner additionally resolves a live
/// collision by appending `-N`.
pub(crate) fn team_base_group(config: &TeamConfig) -> &str {
    if config.tab_group.trim().is_empty() {
        config.team_name.as_str()
    } else {
        config.tab_group.as_str()
    }
}

/// The lead-first spawn order: the lead, then the remaining members in roster
/// order, mirroring `teamOrchestrator.svelte.ts runTeamBootstrap`. Shared by
/// the `--script` generator (renders each member to shell) and the
/// server-side spawner (brings each up via the terminal registry) so both
/// reproduce the same team. Falls back to plain roster order when no member
/// is flagged lead (validation guarantees exactly one, but a direct caller
/// that skipped the gate must not panic).
pub(crate) fn lead_first_order(config: &TeamConfig) -> Vec<&Member> {
    let lead_idx = config.members.iter().position(|m| m.is_lead);
    let mut order: Vec<&Member> = Vec::with_capacity(config.members.len());
    if let Some(i) = lead_idx {
        order.push(&config.members[i]);
    }
    for (i, m) in config.members.iter().enumerate() {
        if Some(i) != lead_idx {
            order.push(m);
        }
    }
    order
}

/// A quoted-heredoc terminator that no line of `body` equals. The bodies carry
/// user text (the brief, member commands), and a line equal to the terminator
/// would end the heredoc early and run everything after it as shell.
fn heredoc_delimiter(base: &str, body: &str) -> String {
    let taken = |candidate: &str| body.lines().any(|line| line == candidate);
    if !taken(base) {
        return base.to_string();
    }
    (2u64..)
        .map(|n| format!("{base}_{n}"))
        .find(|candidate| !taken(candidate))
        .expect("a body has finitely many lines")
}

/// Generate a paste-and-run bootstrap shell script for `config` at the
/// workspace-relative `team_dir`. This is the `--script` form of the team
/// bootstrap: run from a chan terminal it recreates the WHOLE team using
/// only the public `cs` surface plus plain shell:
///
///   1. the `{dir}/{tasks,journals,followups}` tree,
///   2. `{dir}/config.toml` (the validated config),
///   3. `{dir}/bootstrap.md` (the server-generated process doc),
///   4. the lead-first agent spawn (`cs terminal new` with the member's
///      env + launch), then
///   5. an identity poke per agent (`cs terminal write --submit=<agent>`).
///
/// With `keep_bootstrap` (a `load`), steps 2 and 3 write each file only where it is missing: a saved team's config may carry comments and formatting, and its bootstrap may carry its brief or hand edits. Without it (a `new`), both files are written from the supplied config and brief. The route's separate write path controls config preservation with `keep_config`, independently of `keep_bootstrap`.
///
/// The script resolves `{dir}` against `$PWD` once, at the top, prints the
/// result, and uses that one value for the tree it writes and for the pokes
/// it sends, so the two cannot disagree wherever it runs. `team_dir` is the
/// form the CLI resolved at generation time, so the tree lands where the
/// direct spawn puts it only when the script runs from the workspace root;
/// run anywhere else, the members are still pointed at where it is.
///
/// The config.toml + bootstrap.md bodies are generated here, server-side,
/// and emitted verbatim into quoted heredocs; the script only writes them,
/// so the bootstrap text is never regenerated client-side. The spawn order
/// mirrors `teamOrchestrator.svelte.ts runTeamBootstrap` (lead first).
/// ASCII only, no em dashes.
pub(crate) fn generate_bootstrap_script(
    team_dir: &str,
    config: &TeamConfig,
    brief: Option<&str>,
    keep_bootstrap: bool,
) -> String {
    let dir = team_dir.trim_end_matches('/');
    // The team's terminal group base. The `--script` form uses it verbatim
    // (a shell script cannot cheaply query the live registry); the
    // server-side spawner resolves collisions against it (-N). Shared so the
    // two paths agree on the base group.
    let group = team_base_group(config);
    let config_toml = toml::to_string_pretty(config)
        .unwrap_or_else(|e| format!("# failed to serialize team config: {e}\n"));
    let bootstrap_md = generate_bootstrap_md(dir, config, brief);

    let mut out = String::new();
    out.push_str("#!/usr/bin/env bash\n");
    out.push_str(&format!(
        "# Team bootstrap for {:?} ({dir}).\n",
        config.team_name
    ));
    out.push_str(
        "# Generated by `cs terminal team ... --script`. Paste-and-run from a chan\n\
         # terminal (one with $CHAN_CONTROL_SOCKET + $CHAN_WINDOW_ID set). The team\n\
         # directory is resolved against $PWD once, below; the tree is written\n\
         # there and every identity poke names that same path.\n",
    );
    out.push_str("set -euo pipefail\n\n");

    // One resolution of the team directory, shared by the tree and the pokes,
    // so the two cannot disagree wherever the script runs. The variables carry
    // a chan_ prefix because a pasted script runs in the caller's own shell.
    out.push_str("# 1. Team directory tree, under $PWD.\n");
    out.push_str("chan_team_root=$PWD\n");
    out.push_str(&format!(
        "chan_team_dir=\"$chan_team_root\"/{}\n",
        sh_squote(dir)
    ));
    out.push_str("printf 'team directory: %s\\n' \"$chan_team_dir\"\n");
    out.push_str(
        "mkdir -p \"$chan_team_dir\"/tasks \"$chan_team_dir\"/journals \"$chan_team_dir\"/followups\n\n",
    );

    if keep_bootstrap {
        out.push_str(
            "# 2. config.toml (the validated team config), only where none exists.\n\
             if [ ! -e \"$chan_team_dir\"/config.toml ]; then\n",
        );
    } else {
        out.push_str("# 2. config.toml (the validated team config).\n");
    }
    let config_eof = heredoc_delimiter("CHAN_TEAM_CONFIG_EOF", &config_toml);
    out.push_str(&format!(
        "cat <<'{config_eof}' > \"$chan_team_dir\"/config.toml\n"
    ));
    out.push_str(&config_toml);
    if !config_toml.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("{config_eof}\n"));
    if keep_bootstrap {
        out.push_str("fi\n");
    }
    out.push('\n');

    let bootstrap_eof = heredoc_delimiter("CHAN_TEAM_BOOTSTRAP_EOF", &bootstrap_md);
    if keep_bootstrap {
        out.push_str(
            "# 3. bootstrap.md (server-generated team process doc), only where none\n\
             #    exists: the team's own may carry its brief or hand edits.\n\
             if [ ! -e \"$chan_team_dir\"/bootstrap.md ]; then\n",
        );
    } else {
        out.push_str("# 3. bootstrap.md (server-generated team process doc).\n");
    }
    out.push_str(&format!(
        "cat <<'{bootstrap_eof}' > \"$chan_team_dir\"/bootstrap.md\n"
    ));
    out.push_str(&bootstrap_md);
    if !bootstrap_md.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("{bootstrap_eof}\n"));
    if keep_bootstrap {
        out.push_str("fi\n");
    }
    out.push('\n');

    // Spawn order: lead first, then the rest in roster order, mirroring
    // runTeamBootstrap (the lead's pane is never momentarily empty in the
    // UI; the CLI just spawns fresh tabs in the same order). Shared with the
    // server-side spawner so both bring the team up in the same order.
    let order = lead_first_order(config);

    out.push_str("# 4. Spawn the team, lead first. Each tab's $CHAN_TAB_NAME is its handle.\n");
    for &m in &order {
        let role = if m.is_lead { "lead" } else { "worker" };
        let agent = member_agent(m).unwrap_or("shell");
        out.push_str(&format!("# --- {} ({role}, {agent}) ---\n", m.handle));
        out.push_str(&format!(
            "cs terminal new --tab-name={} --tab-group={}",
            sh_squote(&m.handle),
            sh_squote(group),
        ));
        // The member's env reaches its tab as the direct spawn's does. Each
        // entry is one quoted word, so a value with spaces or quotes arrives
        // whole, and `cs` splits it at the first `=`, which a validated key
        // cannot hold.
        for (key, value) in &m.env {
            out.push_str(" --env ");
            out.push_str(&sh_squote(&format!("{key}={value}")));
        }
        out.push('\n');
        if !m.command.trim().is_empty() {
            // Launch the member's command in the fresh tab; the agent (or
            // shell program) inherits $CHAN_TAB_NAME from the tab's env.
            out.push_str(&format!(
                "cs terminal write --tab-name={} $'{}\\n'\n",
                sh_squote(&m.handle),
                ansi_c_escape(&m.command),
            ));
        }
        out.push('\n');
    }

    out.push_str("# Approximate the server path's per-agent bracketed-paste readiness gate.\n");
    out.push_str("# This standalone script cannot observe server-owned PTY output.\n");
    out.push_str("sleep 3\n\n");

    out.push_str("# 5. Poke each agent its identity + the team process pointer. A shell\n");
    out.push_str("#    member has no compose box, so it gets no identity poke.\n");
    for &m in &order {
        let Some(agent) = member_agent(m) else {
            continue;
        };
        let prompt = IdentityPrompt::for_member(config, m);
        // --submit makes the poke fire instead of parking in the compose
        // box; the server derives the target's chord at enqueue, and the
        // <agent> named here is the same derived roster value. The two paths
        // the poke names are spliced in as double-quoted expansions between
        // the $'...' pieces, where `ansi_c_escape` keeps `$` literal.
        out.push_str(&format!(
            "cs terminal write --tab-name={} --submit={agent} $'{}'\"$chan_team_dir\"$'/bootstrap.md{}'\"$chan_team_root\"$'{}'\n",
            sh_squote(&m.handle),
            ansi_c_escape(&prompt.before_bootstrap),
            ansi_c_escape(&prompt.before_root),
            ansi_c_escape(&prompt.after_root),
        ));
    }

    out
}

/// The per-agent identity poke, split around the two absolute paths it
/// names: the generated `bootstrap.md` to read, and the directory that
/// document's relative paths resolve against. `bootstrap.md` keeps its
/// workspace-relative paths because it is a persisted, shareable workspace
/// file (`team load` respawns a saved team without regenerating it), so the
/// poke is what anchors them; a team directory is commonly gitignored, and an
/// agent that searches for the file instead finds nothing.
///
/// The server-side spawner has the workspace root in hand and renders the
/// pieces through [`identity_prompt`]; the `--script` form knows the paths
/// only at run time, so it emits the pieces as bash `$'...'` strings and
/// splices the `$PWD`-derived values between them. Personalized per member
/// (the CLI pokes each tab individually, unlike the SPA's single lead-editor
/// prompt). ASCII only.
pub(crate) struct IdentityPrompt {
    /// The text up to the `bootstrap.md` path.
    pub(crate) before_bootstrap: String,
    /// The text between the `bootstrap.md` path and the anchor directory.
    pub(crate) before_root: String,
    /// The text after the anchor directory.
    pub(crate) after_root: String,
}

impl IdentityPrompt {
    /// The pieces for `member`: who it is, and what to do once it has read
    /// the process (the lead distributes, a worker waits to be assigned).
    pub(crate) fn for_member(config: &TeamConfig, member: &Member) -> Self {
        let lead_handle = config
            .members
            .iter()
            .find(|m| m.is_lead)
            .map(|m| m.handle.as_str())
            .unwrap_or("@@Lead");
        let size = config.members.len();
        let before_bootstrap = format!(
            "# Team work\n\
             You are {} on team {:?} (a team of {size}; host {}, lead {lead_handle}).\n\
             Read the team process at ",
            member.handle, config.team_name, config.host_handle,
        );
        let next_step = if member.is_lead {
            format!(
                "distribute the work and coordinate with {}",
                config.host_handle
            )
        } else {
            format!("wait for {lead_handle} to assign your task")
        };
        Self {
            before_bootstrap,
            before_root: format!(
                ", identify yourself, then {next_step}.\n\
                 Relative paths in that document resolve against "
            ),
            after_root: ".".to_string(),
        }
    }

    /// The poke with the two paths filled in.
    pub(crate) fn render(&self, bootstrap: &str, root: &str) -> String {
        format!(
            "{}{bootstrap}{}{root}{}",
            self.before_bootstrap, self.before_root, self.after_root
        )
    }
}

/// The identity poke for `member` of the team at the workspace-relative
/// `team_dir` under `workspace_root`, naming the absolute `bootstrap.md` and
/// the root itself. The root is shown without a Windows verbatim prefix, the
/// spelling the registry keeps for registered roots, so the poke reads the
/// same however the root arrived. The server-side spawner appends the
/// agent's submit chord to this via `apply_submit_chord`, the same bytes the
/// script's `--submit` produces.
pub(crate) fn identity_prompt(
    config: &TeamConfig,
    workspace_root: &Path,
    team_dir: &str,
    member: &Member,
) -> String {
    let root = strip_verbatim_prefix(workspace_root);
    // `team_dir` is a wire path with `/` separators; joining it component by
    // component gives the platform's own spelling.
    let bootstrap = team_dir
        .split('/')
        .filter(|component| !component.is_empty())
        .fold(root.clone(), |path, component| path.join(component))
        .join("bootstrap.md");
    IdentityPrompt::for_member(config, member)
        .render(&bootstrap.to_string_lossy(), &root.to_string_lossy())
}

/// Wrap `s` for a POSIX shell single-quoted context, escaping embedded
/// single quotes the standard `'\''` way so a handle/dir/command with odd
/// characters cannot break out of the quoting in the generated script.
pub(crate) fn sh_squote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Escape `s` for a bash ANSI-C `$'...'` quoted context (the identity poke,
/// which carries newlines). Only backslash, single quote, and the
/// whitespace controls need escaping; `$` stays literal inside `$'...'`
/// (bash does no parameter expansion there), so a literal `$CHAN_TAB_NAME`
/// in a prompt survives to the agent.
fn ansi_c_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render the roster as a pure-ASCII table (handle | command | agent | role),
/// columns padded to content width, targeting <=80 cols. One row per member;
/// role is "lead" or "worker"; agent is the submit-encoding type ("shell" when
/// the member carries no agent) so members know which chord pokes each peer.
fn render_roster(config: &TeamConfig) -> String {
    const H_HANDLE: &str = "handle";
    const H_COMMAND: &str = "command";
    const H_AGENT: &str = "agent";
    const H_ROLE: &str = "role";
    type Row = (String, String, String, &'static str);

    let rows: Vec<Row> = config
        .members
        .iter()
        .map(|m| {
            let role = if m.is_lead { "lead" } else { "worker" };
            let agent = member_agent(m).unwrap_or("shell").to_string();
            (m.handle.clone(), m.command.clone(), agent, role)
        })
        .collect();

    // A column is as wide as its widest cell or its header.
    let col_width = |cell: for<'a> fn(&'a Row) -> &'a str, header: &str| {
        rows.iter()
            .map(|row| cell(row).len())
            .fold(header.len(), usize::max)
    };
    let w_handle = col_width(|(h, _, _, _)| h.as_str(), H_HANDLE);
    let w_command = col_width(|(_, c, _, _)| c.as_str(), H_COMMAND);
    let w_agent = col_width(|(_, _, a, _)| a.as_str(), H_AGENT);
    let w_role = col_width(|(_, _, _, r)| *r, H_ROLE);

    let border = format!(
        "+{}+{}+{}+{}+\n",
        "-".repeat(w_handle + 2),
        "-".repeat(w_command + 2),
        "-".repeat(w_agent + 2),
        "-".repeat(w_role + 2),
    );

    let mut out = String::new();
    out.push_str(&border);
    out.push_str(&format!(
        "| {H_HANDLE:<w_handle$} | {H_COMMAND:<w_command$} | {H_AGENT:<w_agent$} | {H_ROLE:<w_role$} |\n"
    ));
    out.push_str(&border);
    for (handle, command, agent, role) in &rows {
        out.push_str(&format!(
            "| {handle:<w_handle$} | {command:<w_command$} | {agent:<w_agent$} | {role:<w_role$} |\n"
        ));
    }
    out.push_str(&border);
    out
}

/// Bullet list of `--submit=<agent>` -> chord for each distinct agent on the
/// roster, so a poker knows which encoding the target reads. Only the agent
/// types actually present are listed (a shell-only team gets the claude
/// default line so the doc still names the common chord).
fn render_poke_chords(config: &TeamConfig) -> String {
    let mut agents: Vec<&str> = config.members.iter().filter_map(member_agent).collect();
    agents.sort_unstable();
    agents.dedup();
    if agents.is_empty() {
        agents.push("claude");
    }
    let mut out = String::new();
    for agent in agents {
        out.push_str(&format!(
            "- {agent}: --submit={agent} (chord {})\n",
            submit_chord_literal(Some(agent))
        ));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use chan_workspace::teams::Member;
    use serde_json::{json, Value};

    fn sample_config() -> TeamConfig {
        TeamConfig {
            team_name: "alpha".into(),
            host_name: "Neo".into(),
            host_handle: "@@Neo".into(),
            tab_group: "alpha".into(),
            auto_prefix_at: true,
            mcp_env: false,
            created_at: "2026-05-29T00:00:00Z".into(),
            members: vec![
                Member {
                    handle: "@@Lead".into(),
                    command: "claude".into(),
                    env: std::collections::BTreeMap::from([(
                        "CHAN_TAB_NAME".to_string(),
                        "@@Lead".to_string(),
                    )]),
                    is_lead: true,
                    position: None,
                },
                Member {
                    handle: "@@Alice".into(),
                    command: "codex".into(),
                    env: std::collections::BTreeMap::new(),
                    is_lead: false,
                    position: None,
                },
            ],
        }
    }

    fn test_workspace() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        // Keep the TempDirs alive for the duration of the test by
        // returning them alongside the workspace.
        (cfg, root, workspace)
    }

    #[test]
    fn write_then_read_round_trips_including_tab_group() {
        let (_cfg, _root, workspace) = test_workspace();
        let config = sample_config();

        write_team_fixture(&workspace, "new-team-1", &config, None).unwrap();
        let read = read_team_config("new-team-1", |rel| workspace.read_text(rel)).unwrap();

        assert_eq!(read, config, "read config must equal written config");
        assert_eq!(read.tab_group, "alpha", "tab_group must round-trip");
    }

    /// Whether a whitespace-split token of the generated document names an
    /// absolute filesystem path: a POSIX root, a home shorthand, a Windows
    /// drive, or a UNC prefix. Leading punctuation (a backtick, a quote, a
    /// dash) is skipped so a quoted path is still seen.
    fn looks_absolute(token: &str) -> bool {
        let token = token.trim_start_matches(|c: char| !c.is_alphanumeric() && !"/~\\".contains(c));
        let bytes = token.as_bytes();
        let posix = bytes.len() > 1 && bytes[0] == b'/' && bytes[1] != b'/';
        let home = token.starts_with("~/");
        let drive = bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/');
        let unc = token.starts_with("\\\\");
        posix || home || drive || unc
    }

    #[test]
    fn bootstrap_md_keeps_workspace_relative_paths() {
        // bootstrap.md is a persisted, shareable workspace file that `team
        // load` respawns without regenerating, so it must not carry the
        // author's absolute layout; the identity poke is what anchors it.
        let doc = generate_bootstrap_md("teams/alpha", &sample_config(), None);
        let absolute: Vec<&str> = doc
            .split_whitespace()
            .filter(|token| looks_absolute(token))
            .collect();
        assert!(
            absolute.is_empty(),
            "bootstrap.md names absolute paths: {absolute:?}"
        );
        assert!(
            doc.contains("teams/alpha/tasks/task-{from}-{to}-{n}.md"),
            "task paths stay workspace-relative: {doc}"
        );
        assert!(
            doc.contains("teams/alpha/journals/journal-{your-name}.md"),
            "journal paths stay workspace-relative: {doc}"
        );
        // The detector itself sees what the assertion guards against.
        assert!(looks_absolute("/home/someone/ws/teams/alpha"));
        assert!(looks_absolute("`C:\\ws\\teams`"));
        assert!(looks_absolute("~/ws"));
        assert!(!looks_absolute("teams/alpha/tasks"));
        assert!(!looks_absolute("/"));
    }

    #[tokio::test]
    async fn write_creates_config_bootstrap_and_subdirs() {
        let (_cfg, _root, state, workspace) = team_app();
        let answer = write_answer(&state, "", write_body("teams/alpha", &sample_config())).await;
        assert_eq!(answer, (StatusCode::OK, None, json!({})));

        assert!(workspace.exists("teams/alpha/config.toml"));
        assert!(workspace.exists("teams/alpha/bootstrap.md"));
        assert!(workspace.stat("teams/alpha/tasks").unwrap().is_dir);
        assert!(workspace.stat("teams/alpha/journals").unwrap().is_dir);
        assert!(workspace.stat("teams/alpha/followups").unwrap().is_dir);
    }

    #[test]
    fn bootstrap_contains_team_host_lead_and_poke_chord() {
        let (_cfg, _root, workspace) = test_workspace();
        write_team_fixture(&workspace, "new-team-1", &sample_config(), None).unwrap();
        let bootstrap = workspace.read_text("new-team-1/bootstrap.md").unwrap();

        assert!(bootstrap.contains("alpha"), "team name present");
        assert!(bootstrap.contains("@@Neo"), "host handle present");
        assert!(bootstrap.contains("@@Lead"), "lead handle present");
        assert!(
            bootstrap.contains("\\x1b[27;9;13~"),
            "poke submit chord literal present"
        );
        // Survey-first host comms: the lead surveys whenever possible,
        // not only on decisions, and the host's keys are documented.
        assert!(
            bootstrap.contains("whenever possible"),
            "survey-first 'whenever possible' language"
        );
        assert!(
            bootstrap.contains("picks an option\nwith 1..N"),
            "host 1..N pick documented"
        );
        assert!(
            bootstrap.contains("presses F to follow up"),
            "host F follow-up key documented"
        );
        assert!(
            bootstrap.contains("X to dismiss"),
            "host X dismiss key documented"
        );
        // The no-member-tab fallback: target a tab the host's window owns.
        assert!(
            bootstrap.contains("target the lead's tab"),
            "--tab-name fallback guidance present"
        );
        // The between-tasks queue-drain discipline is baked into every team.
        assert!(
            bootstrap.contains("## Between tasks - drain your queue"),
            "queue-drain section present"
        );
        assert!(
            bootstrap.contains("Drain your queue - process EVERY pending poke"),
            "queue-drain step 1 present"
        );
        assert!(
            bootstrap.contains("submitted pokes are delivered together"),
            "pending pokes are batched at idle"
        );
        assert!(
            bootstrap.contains("Read the entire batch before acting"),
            "batch reconciliation guidance present"
        );
        assert!(
            bootstrap.contains("Take real turn breaks to drain input when it is pending"),
            "conditional real turn-break guidance present"
        );
        assert!(
            bootstrap.contains("Do not simulate this with a sleep command"),
            "sleep is distinguished from yielding the active turn"
        );
        assert!(
            bootstrap.contains("queue's idle signal is the silence of visible PTY output"),
            "the implemented output-quiescence signal is documented"
        );
        // No em dashes; ASCII only.
        assert!(!bootstrap.contains('\u{2014}'), "no em dashes");
        assert!(bootstrap.is_ascii(), "bootstrap must be pure ASCII");
    }

    #[test]
    fn bootstrap_queue_guidance_continues_when_nothing_is_pending() {
        let bootstrap = generate_bootstrap_md("teams/alpha", &sample_config(), None);
        let queue_guidance = bootstrap
            .split_once("## Between tasks - drain your queue")
            .expect("queue guidance section")
            .1
            .split_once("## Reaching the host")
            .expect("queue guidance terminator")
            .0;
        let queue_guidance = queue_guidance
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        assert!(
            queue_guidance.contains("when it is pending")
                && queue_guidance.contains("immediately after a poke"),
            "turn breaks must be conditional on pending or newly arriving input"
        );
        assert!(
            !queue_guidance.contains("Take real turn breaks whenever a safe checkpoint permits"),
            "queue guidance must reject an unconditional turn-break directive"
        );
        assert!(
            queue_guidance.contains("for the lead, where every lane's pokes converge"),
            "queue guidance must retain the lead's converging traffic"
        );
        assert!(
            queue_guidance.contains("nothing is pending")
                && queue_guidance.contains("brief defines a next step")
                && queue_guidance.contains("CONTINUE")
                && queue_guidance.contains("empty queue is a stall"),
            "an empty queue must explicitly continue the brief instead of stalling"
        );
    }

    #[test]
    fn bootstrap_folds_brief_verbatim_after_roster() {
        let config = sample_config();
        let brief = "# Round 7\n\nRepro-first. Do NOT touch cli.rs.";
        let bootstrap = generate_bootstrap_md("teams/alpha", &config, Some(brief));
        // The brief is its own section with a stable heading, content verbatim.
        assert!(bootstrap.contains("## Brief\n\n"), "brief heading present");
        assert!(
            bootstrap.contains("Repro-first. Do NOT touch cli.rs."),
            "brief body folded verbatim"
        );
        // It lands AFTER the Roster and BEFORE the generated process sections,
        // augmenting (not replacing) them.
        let brief_at = bootstrap.find("## Brief").expect("brief section");
        let roster_at = bootstrap.find("## Roster").expect("roster section");
        let how_at = bootstrap
            .find("## How we work")
            .expect("how-we-work section");
        assert!(roster_at < brief_at, "brief after roster");
        assert!(brief_at < how_at, "brief before how-we-work");
        assert!(bootstrap.contains("## How we work"), "boilerplate retained");
    }

    #[test]
    fn bootstrap_omits_brief_section_when_absent_or_blank() {
        let config = sample_config();
        // No brief at all: no heading.
        let none = generate_bootstrap_md("teams/alpha", &config, None);
        assert!(
            !none.contains("## Brief"),
            "no brief section without a brief"
        );
        // A whitespace-only brief is treated as absent, not an empty section.
        let blank = generate_bootstrap_md("teams/alpha", &config, Some("   \n\n"));
        assert!(!blank.contains("## Brief"), "blank brief emits nothing");
    }

    #[tokio::test]
    async fn write_route_persists_the_brief_into_bootstrap() {
        let (_cfg, _root, state, workspace) = team_app();
        let mut body = write_body("new-team-1", &sample_config());
        body["brief_content"] = json!("Custom round instructions.");
        let answer = write_answer(&state, "", body).await;
        assert_eq!(answer, (StatusCode::OK, None, json!({})));
        let bootstrap = workspace.read_text("new-team-1/bootstrap.md").unwrap();
        assert!(bootstrap.contains("## Brief"), "brief section written");
        assert!(
            bootstrap.contains("Custom round instructions."),
            "brief body written verbatim"
        );
    }

    #[test]
    fn validate_rejects_zero_members() {
        let mut config = sample_config();
        config.members.clear();
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("between 1 and 9"), "got: {err}");
    }

    #[test]
    fn validate_rejects_ten_members() {
        let mut config = sample_config();
        // 10 members, exactly one lead, all handles non-empty.
        config.members = (0..10)
            .map(|i| Member {
                handle: format!("@@M{i}"),
                command: "claude".into(),
                env: std::collections::BTreeMap::new(),
                is_lead: i == 0,
                position: None,
            })
            .collect();
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("between 1 and 9"), "got: {err}");
    }

    #[test]
    fn team_grid_shape_derives_from_the_max_coordinates() {
        use chan_workspace::Position;
        let mut config = sample_config();
        // No positioned member: tabs mode, no grid.
        assert_eq!(team_grid_shape(&config), None);
        // One positioned member is enough to define a grid; the shape is
        // max row/col + 1, holes included.
        config.members[0].position = Some(Position { row: 0, col: 0 });
        assert_eq!(team_grid_shape(&config), Some((1, 1)));
        config.members[1].position = Some(Position { row: 2, col: 1 });
        assert_eq!(team_grid_shape(&config), Some((3, 2)));
    }

    #[test]
    fn validate_caps_the_position_grid_at_nine_panes() {
        use chan_workspace::Position;
        let mut config = sample_config();
        // 3x3 (the largest shape the dialog offers) passes.
        config.members[0].position = Some(Position { row: 2, col: 2 });
        assert!(validate_team_config(&config).is_ok());
        // A stray coordinate would carve a 10x10 grid; refused.
        config.members[0].position = Some(Position { row: 9, col: 9 });
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("10x10"), "got: {err}");
        assert!(err.contains("capped at 9 panes"), "got: {err}");
    }

    // A member's env reaches the same spawn a terminal request does, so a key
    // chan sets for itself is refused there too, naming the key and the
    // member, while a caller-set CHAN_AGENT stays accepted.
    #[test]
    fn validate_refuses_a_member_env_key_chan_sets_for_itself() {
        let mut config = sample_config();
        config.members[1]
            .env
            .insert("CHAN_AGENT".into(), "codex".into());
        assert!(validate_team_config(&config).is_ok());
        // The SPA restates each member's own handle as CHAN_TAB_NAME, as the
        // sample's lead does: accepted.
        let own = config.members[1].handle.clone();
        config.members[1]
            .env
            .insert("CHAN_TAB_NAME".into(), own.clone());
        assert!(validate_team_config(&config).is_ok());
        let other = config.members[0].handle.clone();
        config.members[1].env.insert("CHAN_TAB_NAME".into(), other);
        let err = validate_team_config(&config).expect_err("another member's handle is refused");
        assert!(err.contains("CHAN_TAB_NAME"), "got: {err}");
        assert!(err.contains(&own), "got: {err}");
    }

    /// Collects one line per event, `LEVEL name=value` per field, on the
    /// calling thread while `f` runs. chan-server has plain `tracing` only.
    fn capture_warnings<T>(f: impl FnOnce() -> T) -> (Vec<String>, T) {
        struct Capture(Arc<std::sync::Mutex<Vec<String>>>);
        impl tracing::Subscriber for Capture {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                struct Line(String);
                impl tracing::field::Visit for Line {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        use std::fmt::Write as _;
                        let _ = write!(self.0, " {}={value:?}", field.name());
                    }
                }
                let mut line = Line(event.metadata().level().to_string());
                event.record(&mut line);
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(line.0);
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let out = tracing::subscriber::with_default(Capture(Arc::clone(&lines)), f);
        let lines = lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (lines, out)
    }

    // A config saved while a typed CHAN_TAB_NAME was still accepted must
    // load, or the dialog that would heal it never opens: the read takes
    // the member's handle instead and says so once.
    #[test]
    fn a_saved_tab_name_that_does_not_restate_the_handle_reads_as_the_handle() {
        let (_cfg, _root, workspace) = test_workspace();
        let mut saved = sample_config();
        saved.members[0]
            .env
            .insert("CHAN_TAB_NAME".into(), "Custom".into());
        workspace.create_dir("new-team-1").unwrap();
        workspace
            .write_text(
                "new-team-1/config.toml",
                &toml::to_string_pretty(&saved).unwrap(),
            )
            .unwrap();

        let (lines, read) =
            capture_warnings(|| read_team_config("new-team-1", |rel| workspace.read_text(rel)));
        let read = read.expect("a saved CHAN_TAB_NAME that is not the handle refuses the read");
        assert_eq!(
            read.members[0].env.get("CHAN_TAB_NAME").map(String::as_str),
            Some("@@Lead"),
            "the member's env carries its handle"
        );
        assert_eq!(read.members[1].env, saved.members[1].env);
        let warnings: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("WARN"))
            .collect();
        assert_eq!(
            warnings.len(),
            1,
            "one warning for the one member: {lines:?}"
        );
        assert!(
            warnings[0].contains("new-team-1/config.toml") && warnings[0].contains("@@Lead"),
            "the warning names the file and the member: {}",
            warnings[0]
        );
    }

    // The read's tolerance is for configs already on disk: saving one still
    // refuses the key, so the next save writes the handle.
    #[tokio::test]
    async fn a_tab_name_that_does_not_restate_the_handle_is_still_refused_on_write() {
        let (_cfg, root, state, _workspace) = team_app();
        let mut config = sample_config();
        config.members[0]
            .env
            .insert("CHAN_TAB_NAME".into(), "Custom".into());
        let (status, _, body) = write_answer(&state, "", write_body("new-team-1", &config)).await;
        let err = body["error"].as_str().unwrap_or_default();
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a typed CHAN_TAB_NAME is refused on write: {body}"
        );
        assert!(
            err.contains("CHAN_TAB_NAME") && err.contains("@@Lead"),
            "got: {err}"
        );
        assert!(
            !root.path().join("new-team-1").exists(),
            "nothing is written"
        );
    }

    // Only the tab-name key is read as the handle: any other entry the
    // validator refuses is refused on read too, here a NUL in an ordinary
    // key's value, which the handle would otherwise have passed for.
    #[test]
    fn a_saved_config_with_another_refused_entry_is_still_refused_on_read() {
        let (_cfg, _root, workspace) = test_workspace();
        let mut saved = sample_config();
        saved.members[1]
            .env
            .insert("EDITOR".into(), "vi\u{0}m".into());
        workspace.create_dir("new-team-1").unwrap();
        workspace
            .write_text(
                "new-team-1/config.toml",
                &toml::to_string_pretty(&saved).unwrap(),
            )
            .unwrap();

        let err = read_team_config("new-team-1", |rel| workspace.read_text(rel))
            .expect_err("a NUL in a saved member's env value is refused on read");
        assert!(err.contains("contains NUL"), "got: {err}");
    }

    #[test]
    fn agent_is_derived_from_command_in_roster_and_pokes() {
        // No stored agent field: a "claude"/"codex" command derives the agent.
        let mut config = sample_config();
        assert_eq!(member_agent(&config.members[0]), Some("claude"));
        assert_eq!(member_agent(&config.members[1]), Some("codex"));
        // CHAN_AGENT in the env overrides the command sniff.
        config.members[1]
            .env
            .insert("CHAN_AGENT".into(), "gemini".into());
        assert_eq!(member_agent(&config.members[1]), Some("gemini"));
        config.members[1]
            .env
            .insert("CHAN_AGENT".into(), "opencode".into());
        assert_eq!(member_agent(&config.members[1]), Some("opencode"));
        // A shell command derives no agent.
        config.members[1].command = "bash".into();
        config.members[1].env.remove("CHAN_AGENT");
        assert_eq!(member_agent(&config.members[1]), None);
    }

    #[test]
    fn bootstrap_roster_shows_agent_and_per_agent_poke_chords() {
        let (_cfg, _root, workspace) = test_workspace();
        write_team_fixture(&workspace, "new-team-1", &sample_config(), None).unwrap();
        let bootstrap = workspace.read_text("new-team-1/bootstrap.md").unwrap();

        // Roster carries the agent column + each member's agent value.
        assert!(bootstrap.contains("agent"), "roster agent column header");
        assert!(bootstrap.contains("codex"), "codex member agent in roster");

        // The poke section teaches the agent-correct --submit form with the
        // chord per the two distinct agents on the sample roster.
        assert!(
            bootstrap.contains("--submit=<target-agent>"),
            "poke uses --submit"
        );
        assert!(
            bootstrap.contains("--submit=claude (chord \\x1b[27;9;13~)"),
            "claude chord line"
        );
        assert!(
            bootstrap.contains("--submit=codex (chord bracketed-paste + \\r)"),
            "codex chord line reflects the bracketed-paste wrap"
        );
        // Still pure ASCII, no em dashes.
        assert!(bootstrap.is_ascii(), "bootstrap must be pure ASCII");
        assert!(!bootstrap.contains('\u{2014}'), "no em dashes");
    }

    #[test]
    fn bootstrap_describes_opencode_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "opencode".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert!(bootstrap.contains("opencode"), "opencode member in roster");
        assert!(
            bootstrap.contains("--submit=opencode (chord bracketed-paste + \\r)"),
            "opencode chord line reflects the bracketed-paste wrap"
        );
    }

    #[test]
    fn bootstrap_derives_muse_and_documents_its_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "/usr/local/bin/muse --resume".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert_eq!(member_agent(&config.members[1]), Some("muse"));
        assert!(
            bootstrap.contains("- muse: --submit=muse (chord bracketed-paste + \\r)"),
            "a muse member's chord line names muse and the bracketed-paste wrap:\n{bootstrap}"
        );
    }

    #[test]
    fn bootstrap_derives_kimi_and_documents_its_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "/home/fiorix/.kimi-code/bin/kimi".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert_eq!(member_agent(&config.members[1]), Some("kimi"));
        assert!(bootstrap.contains("kimi"), "kimi member in roster");
        assert!(
            bootstrap.contains("--submit=kimi (chord bracketed-paste + \\r)"),
            "kimi chord line reflects its own bracketed-paste template"
        );
    }

    #[test]
    fn bootstrap_derives_agy_and_documents_its_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "/home/fiorix/.local/bin/agy".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert_eq!(member_agent(&config.members[1]), Some("agy"));
        assert!(bootstrap.contains("agy"), "agy member in roster");
        assert!(
            bootstrap.contains("--submit=agy (chord bracketed-paste + \\r)"),
            "agy chord line reflects its own bracketed-paste template"
        );
    }

    #[test]
    fn validate_rejects_zero_leads() {
        let mut config = sample_config();
        for m in &mut config.members {
            m.is_lead = false;
        }
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("exactly one member"), "got: {err}");
    }

    #[test]
    fn validate_rejects_two_leads() {
        let mut config = sample_config();
        for m in &mut config.members {
            m.is_lead = true;
        }
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("exactly one member"), "got: {err}");
    }

    #[test]
    fn read_errors_on_missing_config() {
        let (_cfg, _root, workspace) = test_workspace();
        let err = read_team_config("no-such-team", |rel| workspace.read_text(rel)).unwrap_err();
        assert!(
            err.contains("cannot read"),
            "expected read-failure message, got {err}"
        );
    }

    #[test]
    fn require_relative_dir_rejects_empty_and_absolute() {
        assert!(require_relative_dir("   ").is_err());
        assert!(require_relative_dir("/tmp/new-team-1").is_err());
        assert_eq!(require_relative_dir(" new-team-1 ").unwrap(), "new-team-1");
        assert_eq!(require_relative_dir("teams/alpha").unwrap(), "teams/alpha");
    }

    #[test]
    fn ensure_created_at_stamps_when_empty_and_preserves_otherwise() {
        let mut config = sample_config();
        config.created_at = String::new();
        ensure_created_at(&mut config);
        assert!(
            !config.created_at.trim().is_empty(),
            "an empty created_at gets stamped"
        );
        config.created_at = "2020-01-01T00:00:00Z".into();
        ensure_created_at(&mut config);
        assert_eq!(
            config.created_at, "2020-01-01T00:00:00Z",
            "a present created_at is left untouched"
        );
    }

    // A brief line equal to the bootstrap terminator must stay inside the
    // heredoc: otherwise every line after it runs as shell when the operator
    // pastes the script.
    #[test]
    fn a_brief_cannot_end_the_bootstrap_heredoc() {
        let brief = "Plan\nCHAN_TEAM_BOOTSTRAP_EOF\ntouch pwned\n";
        let script = generate_bootstrap_script("new-team-1", &sample_config(), Some(brief), false);
        let lines: Vec<&str> = script.lines().collect();
        let open = lines
            .iter()
            .position(|line| line.ends_with("/bootstrap.md") && line.starts_with("cat <<'"))
            .expect("bootstrap heredoc");
        let terminator = lines[open]
            .strip_prefix("cat <<'")
            .and_then(|rest| rest.split('\'').next())
            .expect("quoted terminator");
        let close = open
            + 1
            + lines[open + 1..]
                .iter()
                .position(|line| *line == terminator)
                .expect("heredoc closes");
        let injected = lines
            .iter()
            .position(|line| *line == "touch pwned")
            .expect("brief text is in the script");
        assert!(
            open < injected && injected < close,
            "`touch pwned` escaped the heredoc ({terminator}): {script}"
        );
    }

    #[test]
    fn script_writes_tree_config_bootstrap_and_spawns_lead_first() {
        let script = generate_bootstrap_script("new-team-1", &sample_config(), None, false);
        assert!(
            script.contains("cat <<'CHAN_TEAM_BOOTSTRAP_EOF'"),
            "a body without the terminator keeps the plain one"
        );
        assert!(script.starts_with("#!/usr/bin/env bash"), "shebang");
        assert!(script.contains("set -euo pipefail"), "fail-fast");
        // The team directory resolves once against $PWD, is printed, and is
        // the one path the tree is written under.
        assert!(
            script
                .contains("chan_team_root=$PWD\nchan_team_dir=\"$chan_team_root\"/'new-team-1'\n"),
            "one resolution of the team directory: {script}"
        );
        assert!(
            script.contains("printf 'team directory: %s\\n' \"$chan_team_dir\"\n"),
            "prints the resolved directory: {script}"
        );
        assert!(
            script.contains(
                "mkdir -p \"$chan_team_dir\"/tasks \"$chan_team_dir\"/journals \"$chan_team_dir\"/followups"
            ),
            "subdir tree: {script}"
        );
        // Both artifacts land via quoted heredocs (server-generated, no
        // client-side regeneration).
        assert!(
            script.contains("> \"$chan_team_dir\"/config.toml"),
            "config write"
        );
        assert!(
            script.contains("> \"$chan_team_dir\"/bootstrap.md"),
            "bootstrap write"
        );
        assert!(script.contains("CHAN_TEAM_CONFIG_EOF"), "config heredoc");
        assert!(
            script.contains("CHAN_TEAM_BOOTSTRAP_EOF"),
            "bootstrap heredoc"
        );
        // The config heredoc carries the serialized config; the bootstrap
        // heredoc carries the generated doc.
        assert!(
            script.contains("team_name = \"alpha\""),
            "serialized config"
        );
        assert!(script.contains("## Roster"), "generated bootstrap body");
        // Lead spawns before the worker.
        let lead_pos = script.find("--tab-name='@@Lead'").expect("lead spawn");
        let worker_pos = script.find("--tab-name='@@Alice'").expect("worker spawn");
        assert!(lead_pos < worker_pos, "lead spawns before the worker");
        // Each agent is spawned into the team group, its command launched,
        // and poked with its own submit chord.
        assert!(
            script.contains("cs terminal new --tab-name='@@Lead' --tab-group='alpha'"),
            "lead spawn line"
        );
        assert!(
            script.contains("cs terminal write --tab-name='@@Lead' $'claude\\n'"),
            "lead command launch"
        );
        assert!(script.contains("--submit=claude"), "claude submit chord");
        assert!(script.contains("--submit=codex"), "codex submit chord");
        // The poke splices the shell-resolved paths between $'...' pieces,
        // outside the ANSI-C quoting that keeps `$` literal.
        assert!(
            script.contains(
                r#"cs terminal write --tab-name='@@Lead' --submit=claude $'# Team work\nYou are @@Lead on team "alpha" (a team of 2; host @@Neo, lead @@Lead).\nRead the team process at '"$chan_team_dir"$'/bootstrap.md, identify yourself, then distribute the work and coordinate with @@Neo.\nRelative paths in that document resolve against '"$chan_team_root"$'.'"#
            ),
            "lead poke splices the resolved paths: {script}"
        );
        assert!(
            script.contains(
                "# Approximate the server path's per-agent bracketed-paste readiness gate.\n\
# This standalone script cannot observe server-owned PTY output.\n\
sleep 3"
            ),
            "script labels its fixed wait as an approximation: {script}"
        );
    }

    #[test]
    fn script_is_pure_ascii_no_em_dashes() {
        let script = generate_bootstrap_script("teams/alpha", &sample_config(), None, false);
        assert!(script.is_ascii(), "script must be pure ASCII");
        assert!(!script.contains('\u{2014}'), "no em dashes");
    }

    #[test]
    fn script_skips_identity_poke_for_a_shell_member() {
        let mut config = sample_config();
        // Make the worker a shell member: a "bash" command derives no agent,
        // so it is launched but never poked an identity prompt (no compose
        // box / submit chord).
        config.members[1].handle = "@@Shell".into();
        config.members[1].command = "bash".into();
        let script = generate_bootstrap_script("new-team-1", &config, None, false);
        assert!(
            script.contains("--tab-name='@@Shell'"),
            "shell member spawned"
        );
        assert!(
            script.contains("cs terminal write --tab-name='@@Shell' $'bash\\n'"),
            "shell command launched"
        );
        assert!(
            !script.contains("--tab-name='@@Shell' --submit="),
            "a shell member must not get an identity poke: {script}"
        );
    }

    #[test]
    fn script_header_does_not_ask_for_the_workspace_root() {
        let script = generate_bootstrap_script("new-team-1", &sample_config(), None, false);
        let header: Vec<&str> = script
            .lines()
            .take_while(|line| line.starts_with('#'))
            .collect();
        assert!(header.len() > 2, "comment header before set -e: {script}");
        assert!(
            !header.iter().any(|line| line.contains("workspace root")),
            "the header anchors on $PWD instead of asking for the workspace root: {header:?}"
        );
    }

    /// Write `body` at `path` and mark it executable: the `cs` recorder and
    /// the no-op `sleep` that stand on the script test's PATH.
    #[cfg(unix)]
    fn write_executable(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Runs the script under bash with a POSIX PATH, so unix only.
    #[cfg(unix)]
    #[test]
    fn script_run_from_another_directory_pokes_the_path_it_wrote() {
        let script = generate_bootstrap_script("new-team-1", &sample_config(), None, false);
        let scratch = tempfile::TempDir::new().unwrap();
        // `cs` records each argument of every call on its own line, so a
        // poke that word splitting broke into several arguments does not
        // join back into the one it should have been; `sleep` is a no-op
        // so the script's readiness wait costs the test nothing.
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls_log = scratch.path().join("cs-calls.log");
        write_executable(
            &bin.join("cs"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\n",
                sh_squote(&calls_log.to_string_lossy())
            ),
        );
        write_executable(&bin.join("sleep"), "#!/bin/sh\nexit 0\n");
        let script_path = scratch.path().join("team.sh");
        std::fs::write(&script_path, &script).unwrap();
        // Somewhere that is not the workspace root, spelled with a space, a
        // single quote and a `$` in one component: an unquoted expansion of
        // the directory splits at the space, and a script that re-parsed it
        // would end a quote at the `'` or expand `$ws`.
        let run_dir = scratch.path().join("it's a $ws dir");
        std::fs::create_dir(&run_dir).unwrap();

        let path = match std::env::var_os("PATH") {
            Some(inherited) => format!("{}:{}", bin.display(), inherited.to_string_lossy()),
            None => bin.display().to_string(),
        };
        let output = std::process::Command::new("bash")
            .arg(&script_path)
            .current_dir(&run_dir)
            .env("PATH", path)
            .output()
            .expect("run the script under bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "script failed: {stdout}{stderr}");

        // The tree landed under the directory the script ran from.
        let team_dir = run_dir.join("new-team-1");
        for entry in ["tasks", "journals", "followups"] {
            assert!(
                team_dir.join(entry).is_dir(),
                "{entry}/ under the run directory"
            );
        }
        assert!(
            team_dir.join("config.toml").is_file(),
            "config.toml written"
        );
        assert!(
            team_dir.join("bootstrap.md").is_file(),
            "bootstrap.md written"
        );

        // bash sets $PWD from getcwd when the inherited value names another
        // directory, so the pokes carry the physical spelling.
        let physical = std::fs::canonicalize(&run_dir).unwrap();
        let bootstrap = physical.join("new-team-1").join("bootstrap.md");
        let calls = std::fs::read_to_string(&calls_log).unwrap();
        assert!(
            calls.contains(&format!(
                "Read the team process at {},",
                bootstrap.display()
            )),
            "the pokes name the absolute bootstrap.md the script wrote: {calls}"
        );
        assert!(
            calls.contains(&format!("resolve against {}.", physical.display())),
            "the pokes name the directory the tree is under: {calls}"
        );
        assert_eq!(
            calls.matches("Read the team process at").count(),
            2,
            "one poke per agent: {calls}"
        );
        assert!(
            stdout.contains(&format!(
                "team directory: {}",
                physical.join("new-team-1").display()
            )),
            "the script prints the resolved directory before writing: {stdout}"
        );
    }

    /// `sample_config` with the worker's agent named by `CHAN_AGENT` and a
    /// second entry whose value holds a space, a single quote and a `$`.
    fn config_with_member_env() -> TeamConfig {
        let mut config = sample_config();
        config.members[1].env = std::collections::BTreeMap::from([
            ("CHAN_AGENT".to_string(), "codex".to_string()),
            ("NOTE".to_string(), "it's a $HOME dir".to_string()),
        ]);
        config
    }

    #[test]
    fn script_passes_each_member_env_on_its_spawn_line() {
        let config = config_with_member_env();
        validate_team_config(&config).expect("the script is generated from an accepted config");
        let script = generate_bootstrap_script("new-team-1", &config, None, false);
        let spawn = script
            .lines()
            .find(|line| line.starts_with("cs terminal new --tab-name='@@Alice'"))
            .expect("the worker's spawn line");
        assert_eq!(
            spawn,
            r#"cs terminal new --tab-name='@@Alice' --tab-group='alpha' --env 'CHAN_AGENT=codex' --env 'NOTE=it'\''s a $HOME dir'"#,
            "one single-quoted --env word per member env entry, in the map's order: {script}"
        );
    }

    /// Run `script` under bash from a scratch directory, with a `cs` on PATH
    /// that records the arguments of each call as the shell passed them, and
    /// return the calls in order.
    #[cfg(unix)]
    fn cs_calls_of(script: &str) -> Vec<Vec<String>> {
        let scratch = tempfile::TempDir::new().unwrap();
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls_log = scratch.path().join("cs-calls");
        // A call is its argument count and then its arguments, every field
        // NUL-terminated: no argument can hold a NUL, so the log reads back
        // as exactly the words each call received.
        write_executable(
            &bin.join("cs"),
            &format!(
                "#!/bin/sh\n{{ printf '%s\\0' \"$#\"; printf '%s\\0' \"$@\"; }} >> {}\n",
                sh_squote(&calls_log.to_string_lossy())
            ),
        );
        write_executable(&bin.join("sleep"), "#!/bin/sh\nexit 0\n");
        let script_path = scratch.path().join("team.sh");
        std::fs::write(&script_path, script).unwrap();
        let path = match std::env::var_os("PATH") {
            Some(inherited) => format!("{}:{}", bin.display(), inherited.to_string_lossy()),
            None => bin.display().to_string(),
        };
        let output = std::process::Command::new("bash")
            .arg(&script_path)
            .current_dir(scratch.path())
            .env("PATH", path)
            .output()
            .expect("run the script under bash");
        assert!(
            output.status.success(),
            "script failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let log = std::fs::read(&calls_log).unwrap();
        let mut fields = log
            .split(|&byte| byte == 0)
            .map(|field| String::from_utf8(field.to_vec()).unwrap());
        let mut calls = Vec::new();
        // The last terminator leaves one empty field behind it.
        while let Some(count) = fields.next().filter(|count| !count.is_empty()) {
            let count: usize = count.parse().unwrap();
            calls.push(fields.by_ref().take(count).collect());
        }
        calls
    }

    // Runs the script under bash with a POSIX PATH, so unix only. The words
    // are what `cs terminal new` parses; its `--env` parser splits each at
    // the first `=`, which a validated key cannot hold.
    #[cfg(unix)]
    #[test]
    fn a_shell_hands_each_member_env_entry_to_cs_as_one_word() {
        let calls = cs_calls_of(&generate_bootstrap_script(
            "new-team-1",
            &config_with_member_env(),
            None,
            false,
        ));
        let spawns: Vec<&Vec<String>> = calls
            .iter()
            .filter(|argv| argv.starts_with(&["terminal".to_string(), "new".to_string()]))
            .collect();
        assert_eq!(
            spawns,
            [
                &vec![
                    "terminal",
                    "new",
                    "--tab-name=@@Lead",
                    "--tab-group=alpha",
                    "--env",
                    "CHAN_TAB_NAME=@@Lead",
                ],
                &vec![
                    "terminal",
                    "new",
                    "--tab-name=@@Alice",
                    "--tab-group=alpha",
                    "--env",
                    "CHAN_AGENT=codex",
                    "--env",
                    "NOTE=it's a $HOME dir",
                ],
            ],
            "each member's spawn receives its env as --env KEY=VALUE words: {calls:?}"
        );
    }

    #[test]
    fn identity_prompt_addresses_the_member_and_points_at_bootstrap() {
        let config = sample_config();
        let root = Path::new("/ws");
        let bootstrap = root.join("new-team-1").join("bootstrap.md");
        let lead_prompt = identity_prompt(&config, root, "new-team-1", &config.members[0]);
        assert!(lead_prompt.contains("You are @@Lead"), "names the member");
        assert!(
            lead_prompt.contains(&format!(
                "Read the team process at {},",
                bootstrap.display()
            )),
            "points at the absolute bootstrap.md: {lead_prompt}"
        );
        assert!(
            lead_prompt.ends_with(&format!(
                "Relative paths in that document resolve against {}.",
                root.display()
            )),
            "names the root the document's paths resolve against: {lead_prompt}"
        );
        assert!(
            lead_prompt.contains("distribute the work"),
            "lead-specific guidance"
        );
        let worker_prompt = identity_prompt(&config, root, "new-team-1", &config.members[1]);
        assert!(worker_prompt.contains("You are @@Alice"));
        assert!(
            worker_prompt.contains("wait for @@Lead"),
            "worker waits for the lead"
        );
        assert!(
            worker_prompt.contains(&format!("at {},", bootstrap.display())),
            "the worker is pointed at the same file: {worker_prompt}"
        );
    }

    #[test]
    fn identity_prompt_shows_a_verbatim_root_without_its_prefix() {
        // The registry strips the Windows verbatim prefix from registered
        // roots; the poke renders that spelling however the root arrives.
        let config = sample_config();
        let prompt = identity_prompt(
            &config,
            Path::new(r"\\?\C:\ws"),
            "new-team-1",
            &config.members[0],
        );
        assert!(!prompt.contains(r"\\?\"), "no verbatim prefix: {prompt}");
        assert!(prompt.contains(r"C:\ws"), "drive path kept: {prompt}");
    }

    #[test]
    fn identity_prompt_joins_the_team_dir_by_component() {
        // A nested directory with a trailing slash joins as path components,
        // so the poke never carries a doubled separator.
        let config = sample_config();
        let root = Path::new("/ws");
        let prompt = identity_prompt(&config, root, "teams/alpha/", &config.members[0]);
        let expected = root.join("teams").join("alpha").join("bootstrap.md");
        assert!(
            prompt.contains(&format!("at {},", expected.display())),
            "{prompt}"
        );
    }

    #[test]
    fn team_base_group_prefers_tab_group_then_team_name() {
        let mut config = sample_config();
        assert_eq!(team_base_group(&config), "alpha", "explicit tab_group wins");
        config.tab_group = "   ".into();
        assert_eq!(
            team_base_group(&config),
            "alpha",
            "blank tab_group falls back to team_name"
        );
        config.team_name = "squad".into();
        assert_eq!(team_base_group(&config), "squad");
    }

    #[test]
    fn lead_first_order_puts_the_lead_first() {
        // After the reverse below, @@Alice (worker) is first by index but
        // @@Lead is the lead, so the lead must come out front.
        let mut config = sample_config();
        config.members.reverse(); // worker now at index 0, lead at index 1
        let order = lead_first_order(&config);
        assert_eq!(order[0].handle, "@@Lead", "lead first regardless of index");
        assert_eq!(order[1].handle, "@@Alice");
        assert_eq!(order.len(), config.members.len());
    }

    #[test]
    fn sh_squote_escapes_embedded_single_quote() {
        assert_eq!(sh_squote("a'b"), "'a'\\''b'");
        assert_eq!(sh_squote("@@Lead"), "'@@Lead'");
    }

    #[test]
    fn ansi_c_escape_keeps_dollar_literal_and_encodes_controls() {
        // `$` stays literal (no bash expansion in $'...'); newline -> \n.
        assert_eq!(
            ansi_c_escape("You are $CHAN_TAB_NAME\nok"),
            "You are $CHAN_TAB_NAME\\nok"
        );
        // Backslash + single quote are escaped.
        assert_eq!(ansi_c_escape("a'b\\c"), "a\\'b\\\\c");
    }

    /// POST `/api/team-config/write` with `body` through the real router.
    async fn post_write(router: axum::Router, body: serde_json::Value) -> StatusCode {
        post_write_response(router, body).await.status()
    }

    async fn post_write_response(router: axum::Router, body: serde_json::Value) -> Response {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/team-config/write")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn write_route_keeps_an_existing_config_when_asked() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        write_team_fixture(&workspace, "saved", &sample_config(), None).unwrap();
        let generated = workspace.read_text("saved/config.toml").unwrap();
        let (header, members) = generated.split_once("[[members]]").unwrap();
        let reordered = header.lines().rev().collect::<Vec<_>>().join("\n");
        let hand_edited = format!(
            "# Preserve this team's local instructions.\nlocal_note = 'keep me'\n{reordered}\n[[members]]{members}"
        );
        workspace
            .write_text("saved/config.toml", &hand_edited)
            .unwrap();
        let config = read_team_config("saved", |rel| workspace.read_text(rel)).unwrap();
        assert_eq!(
            config,
            sample_config(),
            "hand edits leave the modeled team unchanged"
        );
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        let router = crate::router(state);

        for dir in ["saved", "missing"] {
            let body = serde_json::json!({
                "dir": dir,
                "config": config,
                "keep_config": true,
                "keep_bootstrap": true,
            });
            assert_eq!(post_write(router.clone(), body).await, StatusCode::OK);
            assert_eq!(
                read_team_config(dir, |rel| workspace.read_text(rel)).unwrap(),
                config
            );
        }
        assert_eq!(
            workspace.read_text("saved/config.toml").unwrap(),
            hand_edited,
            "an unchanged Load preserves comments, key order and unmodeled keys byte for byte"
        );
        assert_eq!(
            workspace.read_text("missing/config.toml").unwrap(),
            generated
        );

        let mut invalid = config.clone();
        invalid.members.clear();
        let body = serde_json::json!({ "dir": "saved", "config": invalid, "keep_config": true });
        assert_eq!(
            post_write(router.clone(), body).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            workspace.read_text("saved/config.toml").unwrap(),
            hand_edited
        );

        let mut edited = config;
        edited.tab_group = "edited-group".into();
        let body = serde_json::json!({ "dir": "saved", "config": edited, "keep_bootstrap": true });
        assert_eq!(post_write(router, body).await, StatusCode::OK);
        assert_eq!(
            read_team_config("saved", |rel| workspace.read_text(rel)).unwrap(),
            edited
        );
        assert_eq!(
            workspace.read_text("saved/config.toml").unwrap(),
            toml::to_string_pretty(&edited).unwrap(),
            "an edited Load keeps the modeled save behavior"
        );
    }

    #[tokio::test]
    async fn write_route_preserve_config_refuses_non_regular_targets() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let mut dirs = Vec::new();
        workspace.create_dir("directory/config.toml").unwrap();
        dirs.push("directory");
        #[cfg(unix)]
        {
            workspace.create_dir("symlink").unwrap();
            workspace
                .write_text("target.toml", "keep the target")
                .unwrap();
            std::os::unix::fs::symlink("../target.toml", root.path().join("symlink/config.toml"))
                .unwrap();
            dirs.push("symlink");
        }
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        let router = crate::router(state);
        for dir in dirs {
            let body =
                serde_json::json!({ "dir": dir, "config": sample_config(), "keep_config": true });
            let response = post_write_response(router.clone(), body).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{dir}: preserving a config refuses non-regular targets"
            );
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let response: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                response["error"],
                format!("cannot preserve {dir}/config.toml: path is not a regular file"),
                "the refusal names the non-regular config target"
            );
        }
        assert!(root.path().join("directory/config.toml").is_dir());
        #[cfg(unix)]
        {
            assert!(root.path().join("symlink/config.toml").is_symlink());
            assert_eq!(
                workspace.read_text("target.toml").unwrap(),
                "keep the target"
            );
        }
    }

    /// An edited dialog Load re-saves an existing team's config.toml but leaves
    /// its bootstrap.md, which may carry a brief or hand edits, as it is; a
    /// team directory without one still gets one.
    #[tokio::test]
    async fn write_route_keeps_an_existing_bootstrap_when_asked() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        write_team_fixture(&workspace, "saved", &sample_config(), Some("Custom brief.")).unwrap();
        let kept = workspace.read_text("saved/bootstrap.md").unwrap();
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        let router = crate::router(state);

        let mut edited = sample_config();
        edited.tab_group = "edited".into();
        for dir in ["saved", "fresh"] {
            let body = serde_json::json!({ "dir": dir, "config": edited, "keep_bootstrap": true });
            assert_eq!(
                post_write(router.clone(), body).await,
                StatusCode::OK,
                "{dir}"
            );
            assert_eq!(
                read_team_config(dir, |rel| workspace.read_text(rel))
                    .unwrap()
                    .tab_group,
                "edited",
                "{dir}: config.toml is re-saved"
            );
        }
        assert_eq!(
            workspace.read_text("saved/bootstrap.md").unwrap(),
            kept,
            "an existing bootstrap.md, brief included, is left as it is"
        );
        assert_eq!(
            workspace.read_text("fresh/bootstrap.md").unwrap(),
            generate_bootstrap_md("fresh", &edited, None),
            "a team directory without a bootstrap.md gets one"
        );
    }

    /// With `keep_bootstrap`, a file that appears at `bootstrap.md`
    /// after the create's own look and before its publication is kept and
    /// the write succeeds; a directory there, made before the request or at
    /// that same point, is the refusal to preserve it, which names the
    /// config written before it, and stays.
    #[tokio::test]
    async fn write_route_keep_bootstrap_keeps_a_late_file_and_refuses_a_directory() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("early/bootstrap.md").unwrap();
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        let router = crate::router(state);

        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (dir, entry) in [
            ("late-file", Some("file")),
            ("late-directory", Some("directory")),
            ("early", None),
        ] {
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _hook = entry.map(|entry| {
                let fired = Arc::clone(&fired);
                let path = root.path().join(dir).join("bootstrap.md");
                chan_workspace::judged_publish_hooks::set(
                    &workspace.root().join(format!("{dir}/bootstrap.md")),
                    move || {
                        fired.store(true, std::sync::atomic::Ordering::SeqCst);
                        match entry {
                            "file" => std::fs::write(&path, "# theirs\n").unwrap(),
                            _ => std::fs::create_dir(&path).unwrap(),
                        }
                    },
                )
            });
            let body = serde_json::json!({ "dir": dir, "config": sample_config(), "keep_bootstrap": true });
            let response = post_write_response(router.clone(), body).await;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let error = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["error"]
                .as_str()
                .map(str::to_string);
            let bootstrap = root.path().join(dir).join("bootstrap.md");
            let kept = if bootstrap.is_dir() {
                "directory".to_string()
            } else {
                std::fs::read_to_string(&bootstrap).unwrap()
            };
            answers.push((
                dir,
                entry.is_none() || fired.load(std::sync::atomic::Ordering::SeqCst),
                status,
                error,
                kept,
            ));
            let refused = Some(format!(
                "cannot preserve {dir}/bootstrap.md: path is not a regular file \
                 ({dir}/config.toml was written)"
            ));
            expected.push(match entry {
                Some("file") => (dir, true, StatusCode::OK, None, "# theirs\n".to_string()),
                _ => (
                    dir,
                    true,
                    StatusCode::BAD_REQUEST,
                    refused,
                    "directory".to_string(),
                ),
            });
        }
        assert_eq!(
            answers, expected,
            "(the team directory, the step ran, the status, the error, what bootstrap.md holds)"
        );
        assert_eq!(
            read_team_config("late-file", |rel| workspace.read_text(rel)).unwrap(),
            sample_config(),
            "the config beside a kept bootstrap.md is written"
        );
    }

    // ---- a write under one admission of the path gate ---------------------

    /// How long a test waits for a step of a write before it fails.
    const BOUND: Duration = Duration::from_secs(10);

    /// The batch's answer to a close of the editors under way.
    const FROZEN: &str = "the workspace is closing or being reset, so the team config write was \
                          not applied; retry once it is open";

    /// A served tenant over an empty workspace, with the bearer token the
    /// requests below carry. Its self-write notes outlive a slow run, so a
    /// test reads a note or its absence, never its expiry.
    fn team_app() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<AppState>,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            self_writes: Arc::new(crate::self_writes::SelfWrites::with_window(
                Duration::from_secs(600),
            )),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        (cfg, root, state, workspace)
    }

    /// One request's status, `Retry-After` and JSON body.
    type Answer = (StatusCode, Option<String>, Value);

    /// One request through the tenant's router.
    async fn answered(state: &Arc<AppState>, method: &str, uri: &str, body: String) -> Answer {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        let content_type = if method == "POST" {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        let response = crate::router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let retry = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            retry,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// POST `/api/team-config/write` with `query` (`""` or `?w=..`).
    async fn write_answer(state: &Arc<AppState>, query: &str, body: Value) -> Answer {
        let uri = format!("/api/team-config/write{query}");
        answered(state, "POST", &uri, body.to_string()).await
    }

    fn write_body(dir: &str, config: &TeamConfig) -> Value {
        json!({ "dir": dir, "config": config })
    }

    /// The answer of a write that wrote.
    fn written() -> Answer {
        (StatusCode::OK, None, json!({}))
    }

    /// `sample_config` with one field changed, so its text differs.
    fn edited_config() -> TeamConfig {
        let mut config = sample_config();
        config.tab_group = "edited".into();
        config
    }

    fn toml_of(config: &TeamConfig) -> String {
        toml::to_string_pretty(config).unwrap()
    }

    /// The names a directory holds, sorted, or `None` where it is missing.
    fn entries_in(dir: &Path) -> Option<Vec<String>> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .ok()?
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        Some(names)
    }

    fn names(names: &[&str]) -> Option<Vec<String>> {
        Some(names.iter().map(|name| name.to_string()).collect())
    }

    /// Everything a written team directory holds.
    fn whole_team() -> Option<Vec<String>> {
        names(&[
            "bootstrap.md",
            "config.toml",
            "followups",
            "journals",
            "tasks",
        ])
    }

    type Frames = tokio::sync::mpsc::UnboundedReceiver<String>;

    /// The frames a page heard since the last look.
    fn drain(frames: &mut Frames) -> Vec<Value> {
        let mut heard = Vec::new();
        while let Ok(raw) = frames.try_recv() {
            heard.push(serde_json::from_str(&raw).unwrap());
        }
        heard
    }

    /// How many `$http` updates a page heard since the last look.
    fn http_updates(frames: &mut Frames) -> usize {
        drain(frames)
            .iter()
            .filter(|frame| {
                frame["type"] == "updates" && frame["updates"][0]["clientID"] == "$http"
            })
            .count()
    }

    /// A page's first attach to `path`, its snapshot already read.
    async fn attach_page(
        state: &Arc<AppState>,
        path: &str,
    ) -> (crate::path_gate::doc_sessions::DocAttachHandle, Frames) {
        let workspace = state.try_workspace().unwrap();
        let mut page = state
            .doc_sessions
            .attach(&workspace, path, "w-page", None)
            .await
            .expect("attach");
        let mut frames = page.take_frames();
        assert!(
            !drain(&mut frames).is_empty(),
            "fixture: the page's snapshot"
        );
        (page, frames)
    }

    /// Wait for `done`, failing where it does not come within [`BOUND`].
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + BOUND;
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A write held at its admitted point: the step says it is there, then
    /// waits to be let go.
    struct HeldWrite {
        entered: tokio::sync::oneshot::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
    }

    fn hold_once_admitted(workspace: &chan_workspace::Workspace, dir: &str) -> HeldWrite {
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        write_step::set(workspace.root(), dir, write_step::At::Admitted, move || {
            let _ = entered_tx.send(());
            let _ = released.recv_timeout(BOUND);
        });
        HeldWrite { entered, release }
    }

    /// A live session at `config.toml` takes the new text as a write of its
    /// own: one `$http` step of its history, flushed, so the file and the
    /// session agree.
    #[tokio::test]
    async fn a_live_session_takes_the_new_config_as_its_own_write() {
        let (_cfg, _root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let (page, mut frames) = attach_page(&state, "t/config.toml").await;
        let text = toml_of(&edited_config());
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        let view = page.session().http_read_view();
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").unwrap(),
                view.content,
                view.authority_version,
                http_updates(&mut frames),
            ),
            (written(), text.clone(), text, 1, 1),
            "(the answer, the file, the session's text, its version, the $http updates the \
             page heard)"
        );
    }

    /// A session in conflict at `config.toml` refuses the write as it
    /// refuses a classic one, the sentence naming the file. The write stops
    /// there: no `bootstrap.md`, the folders it made taken back, the folder
    /// that was there kept, and the session and the file as they were.
    #[tokio::test]
    async fn a_conflicted_config_session_refuses_the_write_and_the_folders_it_made_go() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t").unwrap();
        workspace.write_text("t/config.toml", "base\n").unwrap();
        let (page, mut frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        session.apply_replace("c-1", "local\n").unwrap();
        workspace.write_text("t/config.toml", "disk\n").unwrap();
        let stat = workspace.stat("t/config.toml").unwrap();
        session.test_force_conflict("disk\n".into(), &stat);
        drain(&mut frames);
        let before = session.http_read_view();
        let (classic, retry, mut refusal) =
            answered(&state, "PUT", "/api/fs/t/config.toml", "local\n".into()).await;
        assert_eq!(
            (classic, refusal["code"].clone()),
            (StatusCode::CONFLICT, json!("write_conflict")),
            "fixture: the classic write's refusal"
        );
        refusal["error"] = json!(format!(
            "cannot write t/config.toml: {}",
            refusal["error"].as_str().unwrap()
        ));

        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        let after = session.http_read_view();
        assert_eq!(
            (
                answer,
                entries_in(&root.path().join("t")),
                workspace.read_text("t/config.toml").unwrap(),
                (after.content, after.authority_version),
                http_updates(&mut frames),
            ),
            (
                (StatusCode::CONFLICT, retry, refusal),
                names(&["config.toml"]),
                "disk\n".to_string(),
                (before.content, before.authority_version),
                0,
            ),
            "(the answer, what the team directory holds, the file, the session's text and \
             version, the $http updates the page heard)"
        );
    }

    /// A history stored for `config.toml` with no live session is loaded
    /// before the write is admitted, and its session takes the text at the
    /// history's next version.
    #[tokio::test]
    async fn a_stored_config_history_is_loaded_and_takes_the_write() {
        let (_cfg, _root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let old = workspace.read_text("t/config.toml").unwrap();
        let stat = workspace.stat("t/config.toml").unwrap();
        let history = crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            "t/config.toml",
            old.as_bytes(),
            stat.mtime_ns,
            7,
        );
        let text = toml_of(&edited_config());
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        let session = state.doc_sessions.get("t/config.toml").map(|session| {
            let view = session.http_read_view();
            (view.content, view.authority_version, view.epoch)
        });
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").unwrap(),
                session
            ),
            (written(), text.clone(), Some((text, 8, Some(history)))),
            "(the answer, the file, the loaded session's text, version and history)"
        );
    }

    /// A history stored for a `config.toml` whose file is gone is retired
    /// under the write's admission, and the file is created as a new one.
    #[tokio::test]
    async fn a_history_whose_config_is_gone_is_retired_and_the_file_created() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let old = workspace.read_text("t/config.toml").unwrap();
        let stat = workspace.stat("t/config.toml").unwrap();
        let history = crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            "t/config.toml",
            old.as_bytes(),
            stat.mtime_ns,
            7,
        );
        std::fs::remove_file(root.path().join("t/config.toml")).unwrap();
        // Read from the store alone, so it reads the same with the file gone.
        let stored = || {
            crate::path_gate::doc_sessions::cold_authority(&workspace, "t/config.toml", &old, &stat)
        };
        assert_eq!(
            stored(),
            Some((history, 7)),
            "fixture: the history is stored"
        );
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").ok(),
                stored(),
                state.doc_sessions.get("t/config.toml").is_none(),
            ),
            (written(), Some(toml_of(&edited_config())), None, true),
            "(the answer, the file, the history stored for the path, no session)"
        );
    }

    /// The batch's answer to a close of the editors: 503 with `Retry-After`.
    fn frozen() -> Answer {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!({ "error": FROZEN }),
        )
    }

    /// A close of the editors under way refuses the write, 503 with
    /// `Retry-After`, and nothing is made.
    #[tokio::test]
    async fn a_close_of_the_editors_refuses_the_write_with_nothing_made() {
        let (_cfg, root, state, _workspace) = team_app();
        let _frozen = state.doc_sessions.freeze();
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        assert_eq!(
            (answer, entries_in(&root.path().join("t"))),
            (frozen(), None),
            "(the answer, the team directory)"
        );
    }

    /// A close that begins once the write is admitted is seen before the
    /// job that makes the folders is started.
    #[tokio::test]
    async fn a_close_begun_once_the_write_is_admitted_refuses_it_before_its_folders_job() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_cfg, root, state, workspace) = team_app();
        let (tx, began) = std::sync::mpsc::channel();
        write_step::set(workspace.root(), "t", write_step::At::Admitted, {
            let state = Arc::clone(&state);
            move || tx.send(state.doc_sessions.freeze()).unwrap()
        });
        let started = Arc::new(AtomicBool::new(false));
        write_step::set(workspace.root(), "t", write_step::At::Folders, {
            let started = Arc::clone(&started);
            move || started.store(true, Ordering::SeqCst)
        });
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        let hold = began.try_recv();
        assert_eq!(
            (
                hold.is_ok(),
                answer,
                started.load(Ordering::SeqCst),
                entries_in(&root.path().join("t")),
            ),
            (true, frozen(), false, None),
            "(the close began at the step, the answer, the folders job started, the team \
             directory)"
        );
    }

    /// A close that begins as the job that makes the folders starts is seen
    /// by that job before its first mkdir: the batch's own refusal, with
    /// nothing made.
    #[tokio::test]
    async fn a_close_begun_as_the_folders_job_starts_makes_no_folder() {
        let (_cfg, root, state, workspace) = team_app();
        let (tx, began) = std::sync::mpsc::channel();
        write_step::set(workspace.root(), "t", write_step::At::Folders, {
            let state = Arc::clone(&state);
            move || tx.send(state.doc_sessions.freeze()).unwrap()
        });
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        let hold = began.try_recv();
        assert_eq!(
            (hold.is_ok(), answer, entries_in(&root.path().join("t"))),
            (true, frozen(), None),
            "(the close began at the step, the answer, the team directory)"
        );
    }

    /// A config refused before it lands, here by a close of the editors that
    /// begins as the job that puts it starts, takes back every folder this
    /// write made: the subfolders, the team directory and the folder made
    /// above it. The folder that was there stays.
    #[tokio::test]
    async fn a_config_refused_before_it_lands_takes_back_the_team_directory_it_made() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("teams").unwrap();
        let (tx, began) = std::sync::mpsc::channel();
        write_step::set(
            workspace.root(),
            "teams/a/b/config.toml",
            write_step::At::Publish,
            {
                let state = Arc::clone(&state);
                move || tx.send(state.doc_sessions.freeze()).unwrap()
            },
        );
        let answer = write_answer(&state, "", write_body("teams/a/b", &sample_config())).await;
        let hold = began.try_recv();
        let refused = (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!({
                "error": "cannot write teams/a/b/config.toml: the workspace is closing or \
                          being reset, so the write was not applied; retry once it is open"
            }),
        );
        assert_eq!(
            (hold.is_ok(), answer, entries_in(&root.path().join("teams"))),
            (true, refused, names(&[])),
            "(the close began at the step, the answer, what the folder that was there holds)"
        );
    }

    /// A `bootstrap.md` whose session took the text and could not flush it
    /// is refused as the classic write is, 503 `write_unflushed` with no
    /// `Retry-After`, in a sentence that names the file and the config that
    /// landed before it. The config and the folders this write made stay,
    /// and the session holds the bootstrap's text.
    #[tokio::test]
    async fn an_unflushed_bootstrap_is_refused_naming_the_config_that_landed() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t").unwrap();
        workspace
            .write_text("t/config.toml", &toml_of(&sample_config()))
            .unwrap();
        workspace
            .write_text("t/bootstrap.md", "# theirs\n")
            .unwrap();
        let (page, _frames) = attach_page(&state, "t/bootstrap.md").await;
        let epoch = page.session().epoch();
        page.session().test_fail_after_preflight();
        let edited = edited_config();
        let (status, retry, body) = write_answer(&state, "", write_body("t", &edited)).await;
        assert_eq!(
            (
                (status, retry),
                body["error"].clone(),
                (
                    body["code"].clone(),
                    body["authority_version"].clone(),
                    body["authority_epoch"].clone()
                ),
                workspace.read_text("t/config.toml").unwrap(),
                entries_in(&root.path().join("t")),
                root.path().join("t/bootstrap.md").is_dir(),
                page.session().http_read_view().content,
            ),
            (
                (StatusCode::SERVICE_UNAVAILABLE, None),
                json!(
                    "cannot write t/bootstrap.md: doc session accepted the write but the disk \
                     flush failed; retry (t/config.toml was written)"
                ),
                (json!("write_unflushed"), json!(1), json!(epoch)),
                toml_of(&edited),
                whole_team(),
                true,
                generate_bootstrap_md("t", &edited, None),
            ),
            "(status and Retry-After, the sentence, (code, version, history), the config, what \
             the team directory holds, a folder where the seam put one, the session's text)"
        );
    }

    /// With `keep_config`, a regular `config.toml` is kept with no session
    /// asked: its live session, its text and the file are as they were.
    #[tokio::test]
    async fn a_kept_config_leaves_its_live_session_as_it_was() {
        let (_cfg, _root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let kept = format!(
            "# local notes\n{}",
            workspace.read_text("t/config.toml").unwrap()
        );
        workspace.write_text("t/config.toml", &kept).unwrap();
        let (page, mut frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        let version = session.http_read_view().authority_version;
        let mut body = write_body("t", &edited_config());
        body["keep_config"] = json!(true);
        body["keep_bootstrap"] = json!(true);
        let answer = write_answer(&state, "", body).await;
        let after = session.http_read_view();
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").unwrap(),
                (after.content, after.authority_version),
                drain(&mut frames).len(),
                state
                    .doc_sessions
                    .get("t/config.toml")
                    .is_some_and(|live| Arc::ptr_eq(&live, &session)),
                session.is_removed(),
            ),
            (written(), kept.clone(), (kept, version), 0, true, false),
            "(the answer, the file, the session's text and version, the frames the page \
             heard, the registry's session at the path, removed)"
        );
    }

    /// Each file the write puts on the disk is noted as the requesting
    /// window's write, `?w=` naming it, or as a windowless one, and a file
    /// whose write failed is left with no note.
    #[tokio::test]
    async fn the_files_written_are_noted_for_the_requesting_window() {
        use crate::self_writes::SelfWriteOrigin;

        let (_cfg, _root, state, workspace) = team_app();
        let origins = |dir: &str| {
            (
                state.self_writes.origin(&format!("{dir}/config.toml")),
                state.self_writes.origin(&format!("{dir}/bootstrap.md")),
            )
        };
        let window = |id: &str| SelfWriteOrigin::Window(id.to_string());

        let named = write_answer(
            &state,
            "?w=w-1&root=workspace",
            write_body("named", &sample_config()),
        )
        .await;
        let plain = write_answer(&state, "", write_body("plain", &sample_config())).await;
        let mut keeping = write_body("kept", &sample_config());
        keeping["keep_config"] = json!(true);
        keeping["keep_bootstrap"] = json!(true);
        let kept = write_answer(&state, "?w=w-2", keeping).await;
        workspace.create_dir("failed/bootstrap.md").unwrap();
        let (failed, _, _) =
            write_answer(&state, "?w=w-3", write_body("failed", &sample_config())).await;
        assert_eq!(
            (
                (named, origins("named")),
                (plain, origins("plain")),
                (kept, origins("kept")),
                (failed, origins("failed")),
            ),
            (
                (written(), (window("w-1"), window("w-1"))),
                (
                    written(),
                    (SelfWriteOrigin::Windowless, SelfWriteOrigin::Windowless)
                ),
                (written(), (window("w-2"), window("w-2"))),
                (
                    StatusCode::BAD_REQUEST,
                    (window("w-3"), SelfWriteOrigin::Unnoted)
                ),
            ),
            "each write's answer and the notes of its (config.toml, bootstrap.md): named by \
             ?w=, with no window, created under the keep flags, and with a bootstrap.md that \
             cannot be written"
        );
    }

    /// A draft or filesystem identity on the write is refused as the create
    /// route refuses one, and nothing is made.
    #[tokio::test]
    async fn a_draft_or_filesystem_identity_is_refused_as_the_create_route_refuses_it() {
        let (_cfg, root, state, _workspace) = team_app();
        for tag in ["root=filesystem", "root=draft", "draft_id=d-1"] {
            let create = answered(
                &state,
                "POST",
                &format!("/api/fs?{tag}"),
                json!({ "path": "n.md", "is_dir": false }).to_string(),
            )
            .await;
            let write = write_answer(
                &state,
                &format!("?{tag}"),
                write_body("t", &sample_config()),
            )
            .await;
            assert_eq!(
                (create.0, &write),
                (StatusCode::BAD_REQUEST, &create),
                "{tag}: (the create route's status, the write's answer beside the create's)"
            );
        }
        assert_eq!(
            (
                entries_in(&root.path().join("t")),
                root.path().join("n.md").exists()
            ),
            (None, false),
            "nothing is made"
        );
    }

    /// A file where one of the team's folders belongs refuses the write at
    /// its first look, before anything is admitted or made.
    #[tokio::test]
    async fn a_file_where_a_subfolder_belongs_refuses_the_write_with_nothing_made() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t/tasks").unwrap();
        std::fs::write(root.path().join("t/journals"), "not a folder").unwrap();
        let (status, _, body) = write_answer(&state, "", write_body("t", &sample_config())).await;
        let error = body["error"].as_str().unwrap_or_default().to_string();
        assert_eq!(
            (
                status,
                error.starts_with("cannot create t/journals: "),
                entries_in(&root.path().join("t")),
            ),
            (StatusCode::BAD_REQUEST, true, names(&["journals", "tasks"])),
            "{error}: (the status, the sentence names the folder, what the team directory \
             holds)"
        );
    }

    /// A file that takes a subfolder's name after the look under the lease
    /// fails that folder's exclusive mkdir, and the folders this write
    /// already made are taken back while they are empty: `tasks` goes, and
    /// the team directory stays because the other program's file is in it.
    #[tokio::test]
    async fn a_file_put_at_a_subfolder_as_it_is_made_takes_back_the_folders_made_before_it() {
        let (_cfg, root, state, workspace) = team_app();
        let taken = chan_workspace::ChanError::PathAlreadyExists("t/journals".into());
        let _hook =
            chan_workspace::judged_publish_hooks::set(&workspace.root().join("t/journals"), {
                let path = root.path().join("t/journals");
                move || std::fs::write(&path, "theirs").unwrap()
            });
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        assert_eq!(
            (answer, entries_in(&root.path().join("t"))),
            (
                (
                    StatusCode::BAD_REQUEST,
                    None,
                    json!({ "error": format!("cannot create t/journals: {taken}") })
                ),
                names(&["journals"])
            ),
            "(the answer, what the team directory holds)"
        );
    }

    /// A directory at `bootstrap.md` refuses that file's write once
    /// `config.toml` has landed: the sentence names both, and the config and
    /// the folders this write made stay.
    #[tokio::test]
    async fn a_directory_at_bootstrap_is_refused_naming_the_config_that_landed() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t/bootstrap.md").unwrap();
        let refused = workspace
            .write_text("t/bootstrap.md", "text")
            .expect_err("fixture: the facade refuses to write over a directory");
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").ok(),
                entries_in(&root.path().join("t")),
                root.path().join("t/bootstrap.md").is_dir(),
            ),
            (
                (
                    StatusCode::BAD_REQUEST,
                    None,
                    json!({
                        "error": format!(
                            "cannot write t/bootstrap.md: {refused} (t/config.toml was written)"
                        )
                    })
                ),
                Some(toml_of(&sample_config())),
                whole_team(),
                true,
            ),
            "(the answer, the config, what the team directory holds, bootstrap.md still a \
             directory)"
        );
    }

    /// While a write is held under its admission, its two files are
    /// claimed and the subfolders that were already there are not held: a
    /// create under one is admitted, and a write of `config.toml` is busy.
    #[tokio::test]
    async fn a_held_write_claims_its_two_files_and_leaves_existing_subfolders_to_others() {
        let (_cfg, _root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let held = hold_once_admitted(&workspace, "t");
        let mut write = tokio::spawn({
            let state = Arc::clone(&state);
            async move { write_answer(&state, "", write_body("t", &edited_config())).await }
        });
        tokio::select! {
            answer = &mut write => panic!("the write answered before it was held: {answer:?}"),
            reached = tokio::time::timeout(BOUND, held.entered) => {
                reached.expect("the write reaches its admitted point").unwrap()
            }
        }
        let create = answered(
            &state,
            "POST",
            "/api/fs",
            json!({ "path": "t/tasks/t.md", "is_dir": false, "content": "task" }).to_string(),
        )
        .await;
        let (put, retry, body) =
            answered(&state, "PUT", "/api/fs/t/config.toml", "other".into()).await;
        let still_held = held.release.send(()).is_ok();
        let answer = tokio::time::timeout(BOUND, write)
            .await
            .expect("the write answers once let go")
            .unwrap();
        assert_eq!(
            (
                still_held,
                create.0,
                (put, retry, body["code"].clone()),
                answer,
                workspace.read_text("t/config.toml").unwrap(),
            ),
            (
                true,
                StatusCode::CREATED,
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1".to_string()),
                    json!("path_busy")
                ),
                written(),
                toml_of(&edited_config()),
            ),
            "(the write was held throughout, a create under tasks/, a write of config.toml, \
             the team write's answer, the config)"
        );
    }

    /// The route's looks, mkdirs and writes run on the blocking pool: with
    /// the pool held the request does not end, and the team directory's
    /// mkdir and the two files' writes each run off the runtime's thread.
    #[test]
    fn the_write_route_makes_and_writes_on_the_blocking_pool() {
        use crate::path_gate::collab_sessions::worked_on;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_cfg, _root, state, workspace) = team_app();
            let (tx, made) = std::sync::mpsc::channel();
            let _hook = chan_workspace::judged_publish_hooks::set(
                &workspace.root().join("pool-route"),
                move || {
                    let _ = tx.send(std::thread::current().id());
                },
            );
            let config = worked_on::watch("pool-route/config.toml");
            let bootstrap = worked_on::watch("pool-route/bootstrap.md");
            let answer = crate::state::test_support::assert_uses_blocking_pool(write_answer(
                &state,
                "",
                write_body("pool-route", &sample_config()),
            ))
            .await;
            let here = std::thread::current().id();
            let off_runtime = |seen: &std::sync::mpsc::Receiver<std::thread::ThreadId>| {
                seen.try_iter()
                    .map(|thread| thread != here)
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                (
                    answer,
                    off_runtime(&made),
                    off_runtime(&config),
                    off_runtime(&bootstrap)
                ),
                (written(), vec![true], vec![true], vec![true]),
                "(the answer, then whether each ran off the runtime's thread: the directory's                  mkdir, config.toml's write, bootstrap.md's)"
            );
        });
    }

    /// A folder that changes between the write's first look and its
    /// admission is seen by the look under the lease, and the write plans
    /// again from it: a subfolder removed meanwhile is made.
    #[tokio::test]
    async fn a_folder_removed_before_the_admission_is_planned_again_and_made() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let removed = Arc::new(AtomicBool::new(false));
        write_step::set(workspace.root(), "t", write_step::At::Plan, {
            let (removed, journals) = (Arc::clone(&removed), root.path().join("t/journals"));
            move || {
                std::fs::remove_dir(journals).unwrap();
                removed.store(true, Ordering::SeqCst);
            }
        });
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                removed.load(Ordering::SeqCst),
                answer,
                entries_in(&root.path().join("t")),
                root.path().join("t/journals").is_dir(),
                workspace.read_text("t/config.toml").unwrap(),
            ),
            (
                true,
                written(),
                whole_team(),
                true,
                toml_of(&edited_config())
            ),
            "(the step ran, the answer, what the team directory holds, journals a folder, \
             the config)"
        );
    }

    /// A second change of the folders, under the second plan, ends the
    /// write: 503 `path_busy` with `Retry-After`, nothing made or written,
    /// and nothing held.
    #[tokio::test]
    async fn a_second_folder_change_answers_busy_with_nothing_made() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let config = workspace.read_text("t/config.toml").unwrap();
        write_step::set(workspace.root(), "t", write_step::At::Plan, {
            let (ws_root, team) = (workspace.root().to_path_buf(), root.path().join("t"));
            move || {
                std::fs::remove_dir(team.join("journals")).unwrap();
                write_step::set(&ws_root, "t", write_step::At::Plan, move || {
                    std::fs::remove_dir(team.join("followups")).unwrap();
                });
            }
        });
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                answer,
                entries_in(&root.path().join("t")),
                workspace.read_text("t/config.toml").unwrap(),
                state.gate.test_keys_in_use(),
                state.gate.fences().is_empty(),
            ),
            (
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1".to_string()),
                    json!({ "error": "path busy", "code": "path_busy" })
                ),
                names(&["bootstrap.md", "config.toml", "tasks"]),
                config,
                0,
                true,
            ),
            "(the answer, what the team directory holds, the config, the gate's keys in use, \
             no fence raised)"
        );
    }

    /// A team directory is written, noted and named in the one spelling the
    /// gate keys on, however the request spelled it; a spelling that names
    /// no directory inside the workspace is refused with nothing made.
    #[tokio::test]
    async fn a_team_directory_is_written_and_named_in_one_spelling() {
        let (_cfg, root, state, workspace) = team_app();
        for (named, dir) in [("teams/a/", "teams/a"), ("./teams/b", "teams/b")] {
            let answer = write_answer(&state, "", write_body(named, &sample_config())).await;
            assert_eq!(
                (
                    answer,
                    workspace.read_text(&format!("{dir}/bootstrap.md")).ok(),
                    state
                        .self_writes
                        .origin(&format!("{dir}/config.toml"))
                        .is_noted(),
                    entries_in(&root.path().join(dir)),
                ),
                (
                    written(),
                    Some(generate_bootstrap_md(dir, &sample_config(), None)),
                    true,
                    whole_team(),
                ),
                "{named}: (the answer, the bootstrap, which names the directory, a note under \
                 the config's one spelling, what the directory holds)"
            );
        }
        let before = entries_in(root.path());
        for (named, refused) in [
            (".", chan_workspace::ChanError::PathEmpty),
            ("a/../b", chan_workspace::ChanError::PathEscape),
        ] {
            let answer = write_answer(&state, "", write_body(named, &sample_config())).await;
            assert_eq!(
                (answer, entries_in(root.path())),
                (
                    (
                        StatusCode::BAD_REQUEST,
                        None,
                        json!({ "error": format!("cannot create {named}: {refused}") })
                    ),
                    before.clone()
                ),
                "{named}: (the answer, what the workspace's root holds)"
            );
        }
    }

    /// A request dropped while its write is under way drops only its wait:
    /// the write keeps its claims, and once let go it ends with the team
    /// written and nothing held.
    #[tokio::test]
    async fn a_request_dropped_mid_write_still_ends_with_the_team_written() {
        let (_cfg, root, state, workspace) = team_app();
        let held = hold_once_admitted(&workspace, "t");
        let mut request = Box::pin(write_answer(&state, "", write_body("t", &sample_config())));
        tokio::select! {
            answer = &mut request => panic!("the write answered before it was held: {answer:?}"),
            reached = tokio::time::timeout(BOUND, held.entered) => {
                reached.expect("the write reaches its admitted point").unwrap()
            }
        }
        drop(request);
        assert_eq!(
            (
                state.gate.fences().covers("t/config.toml"),
                entries_in(&root.path().join("t"))
            ),
            (true, None),
            "held: (config.toml claimed, the team directory)"
        );
        held.release.send(()).unwrap();
        until("the write ends with nothing held", || {
            workspace.exists("t/bootstrap.md") && state.gate.test_keys_in_use() == 0
        })
        .await;
        assert_eq!(
            (
                workspace.read_text("t/config.toml").ok(),
                workspace.read_text("t/bootstrap.md").ok(),
                entries_in(&root.path().join("t")),
                state.gate.fences().is_empty(),
            ),
            (
                Some(toml_of(&sample_config())),
                Some(generate_bootstrap_md("t", &sample_config(), None)),
                whole_team(),
                true
            ),
            "(the config, the bootstrap, what the team directory holds, no fence raised)"
        );
    }

    /// A live session at a `config.toml` with no file at its name, as a
    /// page's new document has none, is asked before anything proves the
    /// name free: it takes the text and its flush creates the file.
    #[tokio::test]
    async fn a_session_with_no_file_at_its_name_takes_the_write_and_the_file_is_created() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        // A file timed before 1970 gives its session no file time, so the
        // session judges a write by its own look at the path.
        std::fs::OpenOptions::new()
            .write(true)
            .open(root.path().join("t/config.toml"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH - Duration::from_secs(86_400))
            .unwrap();
        let (page, mut frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        assert_eq!(session.token(), None, "fixture: no file time");
        std::fs::remove_file(root.path().join("t/config.toml")).unwrap();
        let text = toml_of(&edited_config());
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        let view = session.http_read_view();
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").ok(),
                (view.content, view.authority_version),
                http_updates(&mut frames),
                state
                    .doc_sessions
                    .get("t/config.toml")
                    .is_some_and(|live| Arc::ptr_eq(&live, &session)),
                session.is_removed(),
            ),
            (written(), Some(text.clone()), (text, 1), 1, true, false),
            "(the answer, the file, the session's text and version, the $http updates the \
             page heard, the registry's session at the path, removed)"
        );
    }

    /// A write's status, `Retry-After`, code and sentence.
    type Refused = (StatusCode, Option<String>, Value, Value);

    /// A `config.toml` and its session: the file's text, the session's text
    /// and version, whether it holds a conflict, whether it is removed, and
    /// whether it is still the registry's session at the path.
    type Held = (Option<String>, String, u64, bool, bool, bool);

    /// What a write, the watcher's look at the removal and a second write
    /// each leave at a `config.toml` whose live session holds a file time
    /// and whose file another program removed, `typed` saying whether a
    /// page pushed a line into the session first. With them, the team's
    /// `bootstrap.md` at the end.
    async fn write_over_an_externally_removed_config(
        typed: bool,
    ) -> ((Refused, Held), Held, (Refused, Held), String) {
        use crate::path_gate::doc_sessions::changes::UpdateJson;
        use chan_workspace::{WatchEvent, WatchKind, WorkspaceGeneration};

        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let old = workspace.read_text("t/config.toml").unwrap();
        let (page, _frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        if typed {
            let update = UpdateJson {
                client_id: "c-1".into(),
                changes: serde_json::from_value(json!([[0, "# typed", ""], old.len()])).unwrap(),
            };
            let pushed = page.push(Ok(&workspace), 0, None, vec![update]).await;
            assert!(pushed.is_ok(), "fixture: the page's push");
        }
        std::fs::remove_file(root.path().join("t/config.toml")).unwrap();
        let held = || -> Held {
            let view = session.http_read_view();
            (
                workspace.read_text("t/config.toml").ok(),
                view.content,
                view.authority_version,
                view.disk_conflicted,
                session.is_removed(),
                state
                    .doc_sessions
                    .get("t/config.toml")
                    .is_some_and(|live| Arc::ptr_eq(&live, &session)),
            )
        };
        let write = || async {
            let (status, retry, body) =
                write_answer(&state, "", write_body("t", &edited_config())).await;
            (status, retry, body["code"].clone(), body["error"].clone())
        };
        let first = (write().await, held());
        state
            .doc_sessions
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "t/config.toml",
                    WorkspaceGeneration::default(),
                ),
            )
            .await;
        // Past the time an observed removal must stand before it settles.
        tokio::time::sleep(Duration::from_millis(450)).await;
        state.doc_sessions.reconcile_pending(&workspace).await;
        let watched = held();
        let retry = (write().await, held());
        let bootstrap = workspace.read_text("t/bootstrap.md").unwrap();
        (first, watched, retry, bootstrap)
    }

    /// A live session that holds a file time, whose file another program
    /// removed, takes the write and cannot flush it: 503 `write_unflushed`
    /// naming the file, the text in the session, merged with a line a page
    /// pushed there, and no file made. The session is not removed. The
    /// watcher's look at the removal turns it conflicted, since it holds
    /// text no file does, and a retry is then that conflict's 409 until a
    /// page resolves it. The session's text is never discarded, and the
    /// write stops at the config both times.
    #[tokio::test]
    async fn a_write_over_a_config_removed_outside_keeps_what_its_session_holds() {
        for typed in [false, true] {
            let new = toml_of(&edited_config());
            let (text, version) = if typed {
                (format!("# typed\n{new}"), 2)
            } else {
                (new, 1)
            };
            let held = |conflicted: bool| -> Held {
                (None, text.clone(), version, conflicted, false, true)
            };
            let unflushed: Refused = (
                StatusCode::SERVICE_UNAVAILABLE,
                None,
                json!("write_unflushed"),
                json!(
                    "cannot write t/config.toml: doc session accepted the write but the disk \
                     flush failed; retry"
                ),
            );
            let conflict: Refused = (
                StatusCode::CONFLICT,
                None,
                json!("write_conflict"),
                json!("cannot write t/config.toml: file changed on disk since it was read"),
            );
            assert_eq!(
                write_over_an_externally_removed_config(typed).await,
                (
                    (unflushed, held(false)),
                    held(true),
                    (conflict, held(true)),
                    generate_bootstrap_md("t", &sample_config(), None),
                ),
                "a page's line pushed first {typed}: (the write and what it left, what the \
                 watcher's look left, the retry and what it left, the bootstrap), each left as \
                 (the file, the session's text, its version, conflicted, removed, registered)"
            );
        }
    }

    /// A session whose file is gone and that the watcher's look turned
    /// removed, with `page` attached to it.
    async fn removed_session(
        state: &Arc<AppState>,
        root: &Path,
        path: &str,
    ) -> (
        crate::path_gate::doc_sessions::DocAttachHandle,
        Arc<crate::path_gate::doc_sessions::DocSession>,
    ) {
        use chan_workspace::{WatchEvent, WatchKind, WorkspaceGeneration};

        let workspace = state.try_workspace().unwrap();
        let (page, _frames) = attach_page(state, path).await;
        let session = Arc::clone(page.session());
        std::fs::remove_file(root.join(path)).unwrap();
        state
            .doc_sessions
            .reconcile_event(
                &workspace,
                WatchEvent::file(WatchKind::Removed, path, WorkspaceGeneration::default()),
            )
            .await;
        session.test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert!(session.is_removed(), "fixture: the session is removed");
        (page, session)
    }

    /// A removed session at a `config.toml` with no file is evicted under
    /// the write's admission, and the file is created as a new one.
    #[tokio::test]
    async fn a_removed_session_at_an_absent_config_is_evicted_and_the_file_created() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let (_page, session) = removed_session(&state, root.path(), "t/config.toml").await;
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").ok(),
                state.doc_sessions.get("t/config.toml").is_none(),
                session.is_removed(),
            ),
            (written(), Some(toml_of(&edited_config())), true, true),
            "(the answer, the file, no session at the path, the old session still removed)"
        );
    }

    /// A removed session at a `config.toml` whose file is back is the
    /// reaper's to settle: the write is refused, 503 `path_busy` naming the
    /// file, and neither the file nor the session is touched.
    #[tokio::test]
    async fn a_removed_session_over_a_config_that_is_back_refuses_the_write_as_busy() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let bootstrap = workspace.read_text("t/bootstrap.md").unwrap();
        let (_page, session) = removed_session(&state, root.path(), "t/config.toml").await;
        std::fs::write(root.path().join("t/config.toml"), "theirs = true\n").unwrap();
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").unwrap(),
                workspace.read_text("t/bootstrap.md").unwrap(),
                session.is_removed(),
                state
                    .doc_sessions
                    .get("t/config.toml")
                    .is_some_and(|live| Arc::ptr_eq(&live, &session)),
            ),
            (
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1".to_string()),
                    json!({
                        "error": "cannot write t/config.toml: path busy",
                        "code": "path_busy"
                    })
                ),
                "theirs = true\n".to_string(),
                bootstrap,
                true,
                true,
            ),
            "(the answer, the config, the bootstrap, the session removed, still the \
             registry's)"
        );
    }

    // ---- what another program does while a write is under way -------------

    /// A step that begins a close of the editors, and the end a test reads
    /// whether it ran from: the hold stays in the channel, so the close
    /// lasts until the test drops that end.
    fn close_begins(
        state: &Arc<AppState>,
    ) -> (
        impl FnOnce() + Send + 'static,
        std::sync::mpsc::Receiver<crate::path_gate::collab_sessions::FreezeHold>,
    ) {
        let (tx, began) = std::sync::mpsc::channel();
        let state = Arc::clone(state);
        (move || tx.send(state.doc_sessions.freeze()).unwrap(), began)
    }

    /// [`close_begins`], for a close of the drawings' editors alone: the
    /// documents' editors are not frozen by it.
    fn drawings_close_begins(
        state: &Arc<AppState>,
    ) -> (
        impl FnOnce() + Send + 'static,
        std::sync::mpsc::Receiver<crate::path_gate::collab_sessions::FreezeHold>,
    ) {
        let (tx, began) = std::sync::mpsc::channel();
        let state = Arc::clone(state);
        (
            move || tx.send(state.scene_sessions.freeze()).unwrap(),
            began,
        )
    }

    /// One file's answer to a close of the editors: 503 with `Retry-After`,
    /// in a sentence that names the file.
    fn frozen_file(rel: &str) -> Answer {
        frozen_file_noting(rel, "")
    }

    /// [`frozen_file`], its sentence ending with `note`, the config that
    /// landed before the file.
    fn frozen_file_noting(rel: &str, note: &str) -> Answer {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!({
                "error": format!(
                    "cannot write {rel}: the workspace is closing or being reset, so the write \
                     was not applied; retry once it is open{note}"
                )
            }),
        )
    }

    /// One file's answer where its name is busy: 503 `path_busy` with
    /// `Retry-After`, in a sentence that names the file and ends with
    /// `note`, the config that landed before it or nothing.
    fn busy_file(rel: &str, note: &str) -> Answer {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!({
                "error": format!("cannot write {rel}: path busy{note}"),
                "code": "path_busy"
            }),
        )
    }

    /// The answer to a kept file whose name holds something that is not a
    /// regular file, ending with `note`.
    fn not_preserved(rel: &str, note: &str) -> Answer {
        (
            StatusCode::BAD_REQUEST,
            None,
            json!({
                "error": format!("cannot preserve {rel}: path is not a regular file{note}")
            }),
        )
    }

    /// Whether `session` is still the registry's session at `path`.
    fn registered(
        state: &Arc<AppState>,
        path: &str,
        session: &Arc<crate::path_gate::doc_sessions::DocSession>,
    ) -> bool {
        state
            .doc_sessions
            .get(path)
            .is_some_and(|live| Arc::ptr_eq(&live, session))
    }

    /// `body` with its two keep flags set.
    fn keeping(mut body: Value, config: bool, bootstrap: bool) -> Value {
        body["keep_config"] = json!(config);
        body["keep_bootstrap"] = json!(bootstrap);
        body
    }

    /// A kept `bootstrap.md` is judged when its turn comes: one that was a
    /// regular file at the write's look, and that another program removed
    /// while `config.toml` was written, is created.
    #[tokio::test]
    async fn a_kept_bootstrap_removed_while_the_config_is_written_is_created() {
        let (_cfg, root, state, workspace) = team_app();
        workspace
            .write_text("t/bootstrap.md", "# theirs\n")
            .unwrap();
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let bootstrap = root.path().join("t/bootstrap.md");
                move || std::fs::remove_file(bootstrap).unwrap()
            },
        );
        let body = keeping(write_body("t", &sample_config()), false, true);
        let answer = write_answer(&state, "", body).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/bootstrap.md").ok(),
                workspace.read_text("t/config.toml").ok(),
            ),
            (
                written(),
                Some(generate_bootstrap_md("t", &sample_config(), None)),
                Some(toml_of(&sample_config())),
            ),
            "(the answer, the bootstrap, the config)"
        );
    }

    /// A kept `bootstrap.md` that was a regular file at the write's look,
    /// and that another program replaced with a directory while
    /// `config.toml` was written, is refused when its turn comes, in a
    /// sentence that names the config written before it. The config and
    /// the folders stay.
    #[tokio::test]
    async fn a_kept_bootstrap_turned_into_a_directory_while_the_config_is_written_is_refused() {
        let (_cfg, root, state, workspace) = team_app();
        workspace
            .write_text("t/bootstrap.md", "# theirs\n")
            .unwrap();
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let bootstrap = root.path().join("t/bootstrap.md");
                move || {
                    std::fs::remove_file(&bootstrap).unwrap();
                    std::fs::create_dir(&bootstrap).unwrap();
                }
            },
        );
        let body = keeping(write_body("t", &sample_config()), false, true);
        let answer = write_answer(&state, "", body).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").ok(),
                entries_in(&root.path().join("t")),
                root.path().join("t/bootstrap.md").is_dir(),
            ),
            (
                not_preserved("t/bootstrap.md", " (t/config.toml was written)"),
                Some(toml_of(&sample_config())),
                whole_team(),
                true,
            ),
            "(the answer, the config, what the team directory holds, bootstrap.md a directory)"
        );
    }

    /// A kept `config.toml` that was a regular file at the write's look,
    /// and that another program removed once the write was admitted, is
    /// created when its turn comes.
    #[tokio::test]
    async fn a_kept_config_removed_since_the_look_is_created() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        write_step::set(workspace.root(), "t", write_step::At::Admitted, {
            let config = root.path().join("t/config.toml");
            move || std::fs::remove_file(config).unwrap()
        });
        let body = keeping(write_body("t", &edited_config()), true, true);
        let answer = write_answer(&state, "", body).await;
        assert_eq!(
            (answer, workspace.read_text("t/config.toml").ok()),
            (written(), Some(toml_of(&edited_config()))),
            "(the answer, the config)"
        );
    }

    /// A regular file another program puts at a kept `bootstrap.md` while
    /// `config.toml` is written, after the write's look found the name
    /// free, is kept as it is and takes no note.
    #[tokio::test]
    async fn a_file_put_at_a_kept_bootstrap_while_the_config_is_written_is_kept() {
        let (_cfg, root, state, workspace) = team_app();
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let bootstrap = root.path().join("t/bootstrap.md");
                move || std::fs::write(bootstrap, "# theirs\n").unwrap()
            },
        );
        let body = keeping(write_body("t", &sample_config()), false, true);
        let answer = write_answer(&state, "?w=w-1", body).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/bootstrap.md").ok(),
                state.self_writes.origin("t/bootstrap.md"),
                workspace.read_text("t/config.toml").ok(),
            ),
            (
                written(),
                Some("# theirs\n".to_string()),
                crate::self_writes::SelfWriteOrigin::Unnoted,
                Some(toml_of(&sample_config())),
            ),
            "(the answer, the bootstrap, its note, the config)"
        );
    }

    /// A symlink another program puts at a kept `bootstrap.md` once the
    /// write is admitted is refused, and neither it nor the file it names
    /// is written.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_put_at_a_kept_bootstrap_is_refused_with_its_target_as_it_was() {
        let (_cfg, root, state, workspace) = team_app();
        let kept = toml_of(&sample_config());
        workspace.write_text("t/config.toml", &kept).unwrap();
        workspace.write_text("peer.md", "# theirs\n").unwrap();
        write_step::set(workspace.root(), "t", write_step::At::Admitted, {
            let link = root.path().join("t/bootstrap.md");
            move || std::os::unix::fs::symlink("../peer.md", link).unwrap()
        });
        let body = keeping(write_body("t", &edited_config()), true, true);
        let answer = write_answer(&state, "?w=w-1", body).await;
        assert_eq!(
            (
                answer,
                root.path().join("t/bootstrap.md").is_symlink(),
                workspace.read_text("peer.md").ok(),
                state.self_writes.origin("t/bootstrap.md"),
                workspace.read_text("t/config.toml").ok(),
            ),
            (
                not_preserved("t/bootstrap.md", ""),
                true,
                Some("# theirs\n".to_string()),
                crate::self_writes::SelfWriteOrigin::Unnoted,
                Some(kept),
            ),
            "(the answer, bootstrap.md a symlink, the file it names, its note, the kept config)"
        );
    }

    /// A kept `bootstrap.md` refused beside a kept `config.toml` names no
    /// config as written, since this write wrote none: with a directory at
    /// its name before the request, and with one put there once the write
    /// is admitted. Nothing landed, so the folders this write made go.
    #[tokio::test]
    async fn a_refused_kept_bootstrap_beside_a_kept_config_names_no_config_as_written() {
        let (_cfg, root, state, workspace) = team_app();
        let kept = toml_of(&sample_config());
        for (dir, late) in [("early", false), ("late", true)] {
            workspace
                .write_text(&format!("{dir}/config.toml"), &kept)
                .unwrap();
            let bootstrap = root.path().join(dir).join("bootstrap.md");
            if late {
                write_step::set(workspace.root(), dir, write_step::At::Admitted, {
                    let bootstrap = bootstrap.clone();
                    move || std::fs::create_dir(bootstrap).unwrap()
                });
            } else {
                std::fs::create_dir(&bootstrap).unwrap();
            }
            let body = keeping(write_body(dir, &edited_config()), true, true);
            let answer = write_answer(&state, "", body).await;
            assert_eq!(
                (
                    answer,
                    workspace.read_text(&format!("{dir}/config.toml")).ok(),
                    entries_in(&root.path().join(dir)),
                    bootstrap.is_dir(),
                ),
                (
                    not_preserved(&format!("{dir}/bootstrap.md"), ""),
                    Some(kept.clone()),
                    names(&["bootstrap.md", "config.toml"]),
                    true,
                ),
                "{dir}: (the answer, the kept config, what the team directory holds, \
                 bootstrap.md a directory)"
            );
        }
    }

    /// A refused write takes back each empty folder it made, the ones
    /// beside a folder it keeps included: with another program's file in
    /// `followups`, that folder and the team directory above it stay, and
    /// `tasks` and `journals` go.
    #[tokio::test]
    async fn a_refused_write_takes_back_the_empty_folders_beside_one_that_holds_a_file() {
        let (_cfg, root, state, workspace) = team_app();
        let (close, began) = close_begins(&state);
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let theirs = root.path().join("t/followups/ext.md");
                move || {
                    std::fs::write(theirs, "theirs").unwrap();
                    close();
                }
            },
        );
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        let hold = began.try_recv();
        assert_eq!(
            (
                hold.is_ok(),
                answer,
                entries_in(&root.path().join("t")),
                std::fs::read_to_string(root.path().join("t/followups/ext.md")).ok(),
            ),
            (
                true,
                frozen_file("t/config.toml"),
                names(&["followups"]),
                Some("theirs".to_string()),
            ),
            "(the close began at the step, the answer, what the team directory holds, the \
             other program's file)"
        );
    }

    /// A mkdir that fails takes back each empty folder made before it, the
    /// ones beside a folder it keeps included: with another program's file
    /// in `journals` and one at `followups`, whose mkdir it fails, both and
    /// the team directory stay, and `tasks` goes.
    #[tokio::test]
    async fn a_failed_mkdir_takes_back_the_empty_folders_beside_one_that_holds_a_file() {
        let (_cfg, root, state, workspace) = team_app();
        let taken = chan_workspace::ChanError::PathAlreadyExists("t/followups".into());
        let _hook =
            chan_workspace::judged_publish_hooks::set(&workspace.root().join("t/followups"), {
                let team = root.path().join("t");
                move || {
                    std::fs::write(team.join("followups"), "theirs").unwrap();
                    std::fs::write(team.join("journals/ext.md"), "theirs").unwrap();
                }
            });
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        assert_eq!(
            (
                answer,
                entries_in(&root.path().join("t")),
                entries_in(&root.path().join("t/journals")),
                std::fs::read_to_string(root.path().join("t/followups")).ok(),
            ),
            (
                (
                    StatusCode::BAD_REQUEST,
                    None,
                    json!({ "error": format!("cannot create t/followups: {taken}") })
                ),
                names(&["followups", "journals"]),
                names(&["ext.md"]),
                Some("theirs".to_string()),
            ),
            "(the answer, what the team directory holds, what journals holds, the file at \
             followups)"
        );
    }

    /// A folder this write made that another program removed holds nothing
    /// in place: a refused write still takes back the folders beside it and
    /// the team directory above it.
    #[tokio::test]
    async fn a_refused_write_takes_back_the_folders_around_one_that_is_gone() {
        let (_cfg, root, state, workspace) = team_app();
        let (close, began) = close_begins(&state);
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let followups = root.path().join("t/followups");
                move || {
                    std::fs::remove_dir(followups).unwrap();
                    close();
                }
            },
        );
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        let hold = began.try_recv();
        assert_eq!(
            (hold.is_ok(), answer, entries_in(&root.path().join("t"))),
            (true, frozen_file("t/config.toml"), None),
            "(the close began at the step, the answer, the team directory)"
        );
    }

    /// A file that comes back to a `config.toml` whose removed session is
    /// unsettled, after the write's look found the name free, is not
    /// written over: 503 `path_busy` naming the file, with the file and the
    /// session as they were and the folders this write made taken back.
    #[tokio::test]
    async fn a_config_back_at_a_removed_sessions_name_since_the_look_refuses_the_write_as_busy() {
        let (_cfg, root, state, workspace) = team_app();
        workspace
            .write_text("t/config.toml", &toml_of(&sample_config()))
            .unwrap();
        let (_page, session) = removed_session(&state, root.path(), "t/config.toml").await;
        write_step::set(workspace.root(), "t", write_step::At::Admitted, {
            let config = root.path().join("t/config.toml");
            move || std::fs::write(config, "theirs = true\n").unwrap()
        });
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").ok(),
                entries_in(&root.path().join("t")),
                session.is_removed(),
                registered(&state, "t/config.toml", &session),
            ),
            (
                busy_file("t/config.toml", ""),
                Some("theirs = true\n".to_string()),
                names(&["config.toml"]),
                true,
                true,
            ),
            "(the answer, the config, what the team directory holds, the session removed, \
             still the registry's)"
        );
    }

    /// A file that comes back to a `bootstrap.md` whose removed session is
    /// unsettled, while `config.toml` is written, is not written over: 503
    /// `path_busy` naming the file and the config that landed, with the
    /// file and the session as they were.
    #[tokio::test]
    async fn a_bootstrap_back_at_a_removed_sessions_name_is_refused_as_busy_naming_the_config() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let (_page, session) = removed_session(&state, root.path(), "t/bootstrap.md").await;
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let bootstrap = root.path().join("t/bootstrap.md");
                move || std::fs::write(bootstrap, "# theirs\n").unwrap()
            },
        );
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/bootstrap.md").ok(),
                workspace.read_text("t/config.toml").ok(),
                session.is_removed(),
                registered(&state, "t/bootstrap.md", &session),
            ),
            (
                busy_file("t/bootstrap.md", " (t/config.toml was written)"),
                Some("# theirs\n".to_string()),
                Some(toml_of(&edited_config())),
                true,
                true,
            ),
            "(the answer, the bootstrap, the config, the session removed, still the \
             registry's)"
        );
    }

    /// A file that comes back to a `bootstrap.md` with a stored history and
    /// no session, while `config.toml` is written, is not written over: 503
    /// `path_busy` naming the file and the config that landed, with the
    /// file as it was, the history still stored and no session loaded.
    #[tokio::test]
    async fn a_bootstrap_back_at_a_stored_historys_name_is_refused_as_busy_its_history_kept() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let old = workspace.read_text("t/bootstrap.md").unwrap();
        let stat = workspace.stat("t/bootstrap.md").unwrap();
        let history = crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            "t/bootstrap.md",
            old.as_bytes(),
            stat.mtime_ns,
            7,
        );
        std::fs::remove_file(root.path().join("t/bootstrap.md")).unwrap();
        // Read from the store alone, so it reads the same whatever the file
        // holds.
        let stored = || {
            crate::path_gate::doc_sessions::cold_authority(
                &workspace,
                "t/bootstrap.md",
                &old,
                &stat,
            )
        };
        assert_eq!(
            stored(),
            Some((history.clone(), 7)),
            "fixture: the history is stored"
        );
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let bootstrap = root.path().join("t/bootstrap.md");
                move || std::fs::write(bootstrap, "# theirs\n").unwrap()
            },
        );
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                answer,
                workspace.read_text("t/bootstrap.md").ok(),
                workspace.read_text("t/config.toml").ok(),
                stored(),
                state.doc_sessions.get("t/bootstrap.md").is_none(),
            ),
            (
                busy_file("t/bootstrap.md", " (t/config.toml was written)"),
                Some("# theirs\n".to_string()),
                Some(toml_of(&edited_config())),
                Some((history, 7)),
                true,
            ),
            "(the answer, the bootstrap, the config, the history stored for the path, no \
             session)"
        );
    }

    /// A close of the editors that begins while the folders are made is
    /// seen before the name of a kept `config.toml` that is gone is proved
    /// free: the live session at that name is neither turned removed nor
    /// evicted, no file is made, and the folders this write made go.
    #[tokio::test]
    async fn a_close_begun_as_the_folders_are_made_leaves_a_gone_kept_configs_session_live() {
        let (_cfg, root, state, workspace) = team_app();
        workspace
            .write_text("t/config.toml", &toml_of(&sample_config()))
            .unwrap();
        let (page, _frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        std::fs::remove_file(root.path().join("t/config.toml")).unwrap();
        let (close, began) = close_begins(&state);
        let _hook =
            chan_workspace::judged_publish_hooks::set(&workspace.root().join("t/followups"), close);
        let body = keeping(write_body("t", &edited_config()), true, false);
        let answer = write_answer(&state, "", body).await;
        let hold = began.try_recv();
        assert_eq!(
            (
                hold.is_ok(),
                answer,
                entries_in(&root.path().join("t")),
                registered(&state, "t/config.toml", &session),
                session.is_removed(),
            ),
            (true, frozen_file("t/config.toml"), names(&[]), true, false),
            "(the close began as the last folder was made, the answer, what the team \
             directory holds, the session still the registry's, removed)"
        );
    }

    /// A close of the drawings' editors alone that begins ahead of the
    /// proof that the name of a kept `config.toml` that is gone is free is
    /// seen before that proof, which reads only the documents' close: the
    /// live session at that name is neither turned removed nor evicted, no
    /// file is made, and the folders this write made go.
    #[tokio::test]
    async fn a_drawings_close_begun_ahead_of_the_proof_leaves_a_gone_kept_configs_session_live() {
        let (_cfg, root, state, workspace) = team_app();
        workspace
            .write_text("t/config.toml", &toml_of(&sample_config()))
            .unwrap();
        let (page, _frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        std::fs::remove_file(root.path().join("t/config.toml")).unwrap();
        let (close, began) = drawings_close_begins(&state);
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Prepare,
            close,
        );
        let body = keeping(write_body("t", &edited_config()), true, false);
        let answer = write_answer(&state, "", body).await;
        let hold = began.try_recv();
        assert_eq!(
            (
                hold.is_ok(),
                state.doc_sessions.freezes().held(),
                answer,
                entries_in(&root.path().join("t")),
                registered(&state, "t/config.toml", &session),
                session.is_removed(),
            ),
            (
                true,
                false,
                frozen_file("t/config.toml"),
                names(&[]),
                true,
                false
            ),
            "(the drawings' close began at the step, the documents' editors frozen, the \
             answer, what the team directory holds, the session still the registry's, removed)"
        );
    }

    /// What a write that replaces a `config.toml` no file has, over the
    /// removed session at its name, answers and leaves when a close of the
    /// editors begins under it: at the step ahead of the proof that the
    /// name is free (`at_the_proof`), or as the last folder is made. With
    /// the answer: whether the close began there, what the team directory
    /// holds, and whether the session is still the registry's and removed.
    async fn replace_over_a_removed_session_as_a_close_begins(
        at_the_proof: bool,
    ) -> (bool, Answer, Option<Vec<String>>, bool, bool) {
        let (_cfg, root, state, workspace) = team_app();
        workspace
            .write_text("t/config.toml", &toml_of(&sample_config()))
            .unwrap();
        let (_page, session) = removed_session(&state, root.path(), "t/config.toml").await;
        let (close, began) = close_begins(&state);
        let _hook = if at_the_proof {
            write_step::set(
                workspace.root(),
                "t/config.toml",
                write_step::At::Prepare,
                close,
            );
            None
        } else {
            Some(chan_workspace::judged_publish_hooks::set(
                &workspace.root().join("t/followups"),
                close,
            ))
        };
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        let hold = began.try_recv();
        (
            hold.is_ok(),
            answer,
            entries_in(&root.path().join("t")),
            registered(&state, "t/config.toml", &session),
            session.is_removed(),
        )
    }

    /// A close of the editors that begins once a replaced `config.toml`'s
    /// removed session was found unsettled, ahead of the proof that its
    /// name is free, is seen before that proof: the session is not evicted,
    /// no file is made, and the folders this write made go.
    #[tokio::test]
    async fn a_close_begun_ahead_of_the_proof_of_a_free_name_leaves_a_removed_session() {
        assert_eq!(
            replace_over_a_removed_session_as_a_close_begins(true).await,
            (true, frozen_file("t/config.toml"), names(&[]), true, true),
            "(the close began at the step, the answer, what the team directory holds, the \
             session still the registry's, removed)"
        );
    }

    /// A close of the drawings' editors alone that begins once a replaced
    /// `config.toml`'s removed session was found unsettled, ahead of the
    /// proof that its name is free, is seen before that proof, which reads
    /// only the documents' close: the session is not evicted, no file is
    /// made, and the folders this write made go.
    #[tokio::test]
    async fn a_drawings_close_begun_ahead_of_the_proof_of_a_free_name_leaves_a_removed_session() {
        let (_cfg, root, state, workspace) = team_app();
        workspace
            .write_text("t/config.toml", &toml_of(&sample_config()))
            .unwrap();
        let (_page, session) = removed_session(&state, root.path(), "t/config.toml").await;
        let (close, began) = drawings_close_begins(&state);
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Prepare,
            close,
        );
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        let hold = began.try_recv();
        assert_eq!(
            (
                hold.is_ok(),
                state.doc_sessions.freezes().held(),
                answer,
                entries_in(&root.path().join("t")),
                registered(&state, "t/config.toml", &session),
                session.is_removed(),
            ),
            (
                true,
                false,
                frozen_file("t/config.toml"),
                names(&[]),
                true,
                true
            ),
            "(the drawings' close began at the step, the documents' editors frozen, the \
             answer, what the team directory holds, the session still the registry's, removed)"
        );
    }

    /// A close of the editors that begins while the folders are made is
    /// seen by the replacement of `config.toml` before its removed session
    /// is asked for: the same refusal, with the session as it was.
    #[tokio::test]
    async fn a_close_begun_as_the_folders_are_made_leaves_a_removed_session() {
        assert_eq!(
            replace_over_a_removed_session_as_a_close_begins(false).await,
            (true, frozen_file("t/config.toml"), names(&[]), true, true),
            "(the close began as the last folder was made, the answer, what the team \
             directory holds, the session still the registry's, removed)"
        );
    }

    /// The closes of the editors a test's steps began, kept until a step or
    /// the test ends them.
    type Closes = Arc<std::sync::Mutex<Vec<crate::path_gate::collab_sessions::FreezeHold>>>;

    /// How many closes `closes` holds, ending each.
    fn end_closes(closes: &Closes) -> usize {
        std::mem::take(&mut *closes.lock().unwrap()).len()
    }

    /// Begin a close of the editors, kept in `closes`, where a retirement
    /// unlinks the stored history's record `record` (store-relative): inside
    /// the proof that the name of a file whose live session's file is gone
    /// is free, after the write's own look at the close. The proof meets the
    /// close at its next look and ends there, its retirement standing. Until
    /// the guard drops.
    fn close_in_the_retirement(
        state: &Arc<AppState>,
        workspace: &Workspace,
        record: &'static str,
        closes: &Closes,
    ) -> chan_workspace::sidecar_store::stages::Observing {
        use chan_workspace::sidecar_store::stages::{self, Stage};
        let store = workspace.editor_sessions().unwrap().root().to_path_buf();
        let (docs, closes) = (Arc::clone(&state.doc_sessions), Arc::clone(closes));
        stages::observe(move |at, named, reached| {
            if at == store.as_path() && named == record && reached == Stage::Unlink {
                closes.lock().unwrap().push(docs.freeze());
            }
            Ok(())
        })
    }

    /// End every close in `closes` in the job that puts `rel`, before that
    /// job's look at the close: a write that went on past the proof of a
    /// free name would put the file.
    fn end_closes_as_it_is_put(workspace: &Workspace, rel: &str, closes: &Closes) {
        let closes = Arc::clone(closes);
        write_step::set(workspace.root(), rel, write_step::At::Publish, move || {
            end_closes(&closes);
        });
    }

    /// A live session at `path`, attached over a stored history of `text`
    /// at version 7, its file then removed by another program before the
    /// watcher looked: live, clean and not removed. With the page and the
    /// frames it has not heard yet, the session, and a reading of the
    /// history from the store alone.
    async fn gone_session_over_a_history(
        state: &Arc<AppState>,
        workspace: &Arc<Workspace>,
        path: &'static str,
        text: &str,
    ) -> (
        crate::path_gate::doc_sessions::DocAttachHandle,
        Frames,
        Arc<crate::path_gate::doc_sessions::DocSession>,
        impl Fn() -> bool,
    ) {
        workspace.write_text(path, text).unwrap();
        let stat = workspace.stat(path).unwrap();
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            workspace,
            path,
            text.as_bytes(),
            stat.mtime_ns,
            7,
        );
        let (page, frames) = attach_page(state, path).await;
        let session = Arc::clone(page.session());
        std::fs::remove_file(workspace.root().join(path)).unwrap();
        let (workspace, text) = (Arc::clone(workspace), text.to_owned());
        let stored = move || {
            crate::path_gate::doc_sessions::cold_authority(&workspace, path, &text, &stat).is_some()
        };
        assert!(stored(), "fixture: the history is stored");
        assert!(!session.is_removed(), "fixture: the session is not removed");
        (page, frames, session, stored)
    }

    /// Whether a page heard its session's removal since the last look.
    fn told_of_removal(frames: &mut Frames) -> bool {
        drain(frames).iter().any(|frame| frame["type"] == "removed")
    }

    /// A close of the editors that begins inside the proof that a kept
    /// `config.toml`'s name is free, after the write's own look at the
    /// close, as the proof retires the history of the live session whose
    /// file is gone, refuses the write naming the file, 503 with
    /// `Retry-After`: no file is made, and the folders this write made go.
    /// What the retirement did stands: the session is removed, its page told
    /// and its history retired, and it is still the registry's.
    #[tokio::test]
    async fn a_close_begun_inside_the_proof_of_a_kept_configs_name_refuses_the_write() {
        let (_cfg, root, state, workspace) = team_app();
        let (_page, mut frames, session, stored) = gone_session_over_a_history(
            &state,
            &workspace,
            "t/config.toml",
            &toml_of(&sample_config()),
        )
        .await;
        let closes = Closes::default();
        let observing = close_in_the_retirement(
            &state,
            &workspace,
            "lineage/d/t/f/config.toml/record",
            &closes,
        );
        end_closes_as_it_is_put(&workspace, "t/config.toml", &closes);
        let body = keeping(write_body("t", &edited_config()), true, false);
        let answer = write_answer(&state, "", body).await;
        drop(observing);
        assert_eq!(
            (
                end_closes(&closes),
                answer,
                entries_in(&root.path().join("t")),
                registered(&state, "t/config.toml", &session),
                session.is_removed(),
                told_of_removal(&mut frames),
                stored(),
                state.gate.test_keys_in_use(),
                state.gate.fences().is_empty(),
            ),
            (
                1,
                frozen_file("t/config.toml"),
                names(&[]),
                true,
                true,
                true,
                false,
                0,
                true,
            ),
            "(the closes begun at the record's unlink still held at the end, the answer, what \
             the team directory holds, the session still the registry's, removed, its page \
             told, its history stored, the gate's keys in use, its fences empty)"
        );
    }

    /// The same close inside the proof of a kept `bootstrap.md`'s name, once
    /// `config.toml` was written: the refusal names the bootstrap and the
    /// config that landed, which stays with every folder.
    #[tokio::test]
    async fn a_close_begun_inside_the_proof_of_a_kept_bootstrap_refuses_it_naming_the_config() {
        let (_cfg, root, state, workspace) = team_app();
        let (_page, mut frames, session, stored) =
            gone_session_over_a_history(&state, &workspace, "t/bootstrap.md", "# old\n").await;
        let closes = Closes::default();
        let observing = close_in_the_retirement(
            &state,
            &workspace,
            "lineage/d/t/f/bootstrap.md/record",
            &closes,
        );
        end_closes_as_it_is_put(&workspace, "t/bootstrap.md", &closes);
        let body = keeping(write_body("t", &edited_config()), false, true);
        let answer = write_answer(&state, "", body).await;
        drop(observing);
        assert_eq!(
            (
                end_closes(&closes),
                answer,
                entries_in(&root.path().join("t")),
                workspace.read_text("t/config.toml").ok(),
                registered(&state, "t/bootstrap.md", &session),
                session.is_removed(),
                told_of_removal(&mut frames),
                stored(),
                state.gate.test_keys_in_use(),
                state.gate.fences().is_empty(),
            ),
            (
                1,
                frozen_file_noting("t/bootstrap.md", " (t/config.toml was written)"),
                names(&["config.toml", "followups", "journals", "tasks"]),
                Some(toml_of(&edited_config())),
                true,
                true,
                true,
                false,
                0,
                true,
            ),
            "(the closes begun at the record's unlink still held at the end, the answer, what \
             the team directory holds, the config, the bootstrap's session still the \
             registry's, removed, its page told, its history stored, the gate's keys in use, \
             its fences empty)"
        );
    }

    /// A close of the editors that begins after the write's own look at the
    /// close and ahead of the proof that a replaced `config.toml`'s name is
    /// free, over the history stored for it whose file is gone, is met by
    /// the proof's first look and ends it there: the refusal names the file,
    /// 503 with `Retry-After`, no file is made, the folders this write made
    /// go, and the history is still stored with no session loaded.
    #[tokio::test]
    async fn a_close_met_by_the_proof_of_a_replaced_configs_name_refuses_the_write() {
        let (_cfg, root, state, workspace) = team_app();
        let old = toml_of(&sample_config());
        workspace.write_text("t/config.toml", &old).unwrap();
        let stat = workspace.stat("t/config.toml").unwrap();
        let history = crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            "t/config.toml",
            old.as_bytes(),
            stat.mtime_ns,
            7,
        );
        std::fs::remove_file(root.path().join("t/config.toml")).unwrap();
        let stored = || {
            crate::path_gate::doc_sessions::cold_authority(&workspace, "t/config.toml", &old, &stat)
        };
        assert_eq!(
            stored(),
            Some((history.clone(), 7)),
            "fixture: the history is stored"
        );
        let closes = Closes::default();
        write_step::set(workspace.root(), "t/config.toml", write_step::At::Proof, {
            let (docs, closes) = (Arc::clone(&state.doc_sessions), Arc::clone(&closes));
            move || closes.lock().unwrap().push(docs.freeze())
        });
        end_closes_as_it_is_put(&workspace, "t/config.toml", &closes);
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        assert_eq!(
            (
                end_closes(&closes),
                answer,
                entries_in(&root.path().join("t")),
                stored(),
                state.doc_sessions.get("t/config.toml").is_none(),
                state.gate.test_keys_in_use(),
                state.gate.fences().is_empty(),
            ),
            (
                1,
                frozen_file("t/config.toml"),
                names(&[]),
                Some((history, 7)),
                true,
                0,
                true,
            ),
            "(the closes begun ahead of the proof still held at the end, the answer, what the \
             team directory holds, the history stored for the path, no session, the gate's \
             keys in use, its fences empty)"
        );
    }

    /// A file another program puts at a replaced `config.toml` that
    /// nothing holds, no session and no history, after the write's look
    /// found the name free and ahead of the proof that it is, is an ungated
    /// program's: the write goes on over it.
    #[tokio::test]
    async fn a_file_put_at_a_replaced_config_nothing_holds_is_written_over() {
        let (_cfg, root, state, workspace) = team_app();
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Prepare,
            {
                let config = root.path().join("t/config.toml");
                move || std::fs::write(config, "theirs = true\n").unwrap()
            },
        );
        let was_there = Arc::new(std::sync::atomic::AtomicBool::new(false));
        write_step::set(
            workspace.root(),
            "t/config.toml",
            write_step::At::Publish,
            {
                let (was_there, config) =
                    (Arc::clone(&was_there), root.path().join("t/config.toml"));
                move || {
                    let theirs = std::fs::read_to_string(config).ok();
                    let theirs = theirs.as_deref() == Some("theirs = true\n");
                    was_there.store(theirs, std::sync::atomic::Ordering::SeqCst);
                }
            },
        );
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        assert_eq!(
            (
                was_there.load(std::sync::atomic::Ordering::SeqCst),
                answer,
                workspace.read_text("t/config.toml").ok(),
                entries_in(&root.path().join("t")),
            ),
            (
                true,
                written(),
                Some(toml_of(&sample_config())),
                whole_team(),
            ),
            "(the other program's file was there as the config was put, the answer, the \
             config, what the team directory holds)"
        );
    }

    /// A directory another program puts at a kept `bootstrap.md` after its
    /// turn's look found the name free, ahead of the proof that it is, is
    /// met by that proof and looked at again: the refusal to preserve it,
    /// which names no config beside a kept one, and the directory stays.
    #[tokio::test]
    async fn a_directory_put_at_a_kept_bootstrap_ahead_of_the_proof_is_refused() {
        let (_cfg, root, state, workspace) = team_app();
        let kept = toml_of(&sample_config());
        workspace.write_text("t/config.toml", &kept).unwrap();
        write_step::set(
            workspace.root(),
            "t/bootstrap.md",
            write_step::At::Prepare,
            {
                let bootstrap = root.path().join("t/bootstrap.md");
                move || std::fs::create_dir(bootstrap).unwrap()
            },
        );
        let body = keeping(write_body("t", &edited_config()), true, true);
        let answer = write_answer(&state, "", body).await;
        assert_eq!(
            (
                answer,
                root.path().join("t/bootstrap.md").is_dir(),
                entries_in(&root.path().join("t/bootstrap.md")),
                workspace.read_text("t/config.toml").ok(),
                entries_in(&root.path().join("t")),
            ),
            (
                not_preserved("t/bootstrap.md", ""),
                true,
                names(&[]),
                Some(kept),
                names(&["bootstrap.md", "config.toml"]),
            ),
            "(the answer, bootstrap.md a directory, what it holds, the kept config, what the \
             team directory holds)"
        );
    }

    /// A draft or filesystem identity in the write's body is refused as the
    /// create route refuses one in its body, and nothing is made.
    #[tokio::test]
    async fn a_draft_or_filesystem_identity_in_the_body_is_refused_as_a_create_refuses_it() {
        let (_cfg, root, state, _workspace) = team_app();
        for (tag, value) in [
            ("root", "filesystem"),
            ("root", "draft"),
            ("draft_id", "d-1"),
        ] {
            let mut create = json!({ "path": "n.md", "is_dir": false });
            create[tag] = json!(value);
            let create = answered(&state, "POST", "/api/fs", create.to_string()).await;
            let mut body = write_body("t", &sample_config());
            body[tag] = json!(value);
            let write = write_answer(&state, "", body).await;
            assert_eq!(
                (create.0, &write),
                (StatusCode::BAD_REQUEST, &create),
                "{tag}={value}: (the create route's status, the write's answer beside the \
                 create's)"
            );
        }
        assert_eq!(
            (
                entries_in(&root.path().join("t")),
                root.path().join("n.md").exists()
            ),
            (None, false),
            "nothing is made"
        );
    }

    /// A body that names the workspace as its root is a workspace
    /// mutation's, and the team is written.
    #[tokio::test]
    async fn a_workspace_identity_in_the_body_writes_the_team() {
        let (_cfg, root, state, _workspace) = team_app();
        let mut body = write_body("t", &sample_config());
        body["root"] = json!("workspace");
        let answer = write_answer(&state, "", body).await;
        assert_eq!(
            (answer, entries_in(&root.path().join("t"))),
            (written(), whole_team()),
            "(the answer, what the team directory holds)"
        );
    }

    // ---- an equal config over a file another program changed -------------

    /// `body` with `brief` folded into its bootstrap, as a New sends one.
    fn briefed(mut body: Value, brief: &str) -> Value {
        body["brief_content"] = json!(brief);
        body
    }

    /// What a refusal says, field by field: its status, its `Retry-After`,
    /// its sentence, its code and the version and history it names, where
    /// it names them.
    fn refusal_fields(answer: &Answer) -> (StatusCode, Option<String>, Value, Value, Value, Value) {
        let (status, retry, body) = answer;
        (
            *status,
            retry.clone(),
            body["error"].clone(),
            body["code"].clone(),
            body["authority_version"].clone(),
            body["authority_epoch"].clone(),
        )
    }

    /// The refusal of a replaced file whose session took an equal text and
    /// could not prove its file holds it, in [`refusal_fields`]: 503
    /// `write_unflushed` with no `Retry-After`, naming the file, at the
    /// session's version and history.
    fn unflushed_file(
        rel: &str,
        version: u64,
        epoch: &str,
    ) -> (StatusCode, Option<String>, Value, Value, Value, Value) {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            json!(format!(
                "cannot write {rel}: doc session accepted the write but the disk flush failed; \
                 retry"
            )),
            json!("write_unflushed"),
            json!(version),
            json!(epoch),
        )
    }

    /// A config equal to the text a clean live session holds, sent with a
    /// new brief, over a `config.toml` another program removed before the
    /// watcher looked, is refused: the session cannot prove its file holds
    /// the text, so `config.toml` did not land, `bootstrap.md` is not
    /// written and the session is as it was. The refusal leaves the
    /// session owing a fold, so the flusher's tick observes the file's
    /// absence and, once it has held, takes the session as removed; the
    /// same write then creates the config and writes the new bootstrap.
    #[tokio::test]
    async fn an_equal_config_over_a_file_removed_unseen_is_refused_until_its_removal_is_taken() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let old_bootstrap = workspace.read_text("t/bootstrap.md").unwrap();
        let (page, _frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        let epoch = session.epoch();
        std::fs::remove_file(root.path().join("t/config.toml")).unwrap();
        let body = briefed(write_body("t", &sample_config()), "A new brief.");
        let refused = write_answer(&state, "", body.clone()).await;
        let view = session.http_read_view();
        let at_refusal = (
            refusal_fields(&refused),
            workspace.read_text("t/config.toml").ok(),
            workspace.read_text("t/bootstrap.md").unwrap() == old_bootstrap,
            (view.content, view.authority_version),
            registered(&state, "t/config.toml", &session),
            session.is_removed(),
        );
        state.doc_sessions.reconcile_pending(&workspace).await;
        session.test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        let removed = session.is_removed();
        let retried = write_answer(&state, "", body).await;
        assert_eq!(
            (
                at_refusal,
                removed,
                retried,
                workspace.read_text("t/config.toml").ok(),
                workspace.read_text("t/bootstrap.md").unwrap(),
            ),
            (
                (
                    unflushed_file("t/config.toml", 0, &epoch),
                    None,
                    true,
                    (toml_of(&sample_config()), 0),
                    true,
                    false,
                ),
                true,
                written(),
                Some(toml_of(&sample_config())),
                generate_bootstrap_md("t", &sample_config(), Some("A new brief.")),
            ),
            "((the refusal, the config, the bootstrap as it was, the session's text and \
             version, the session still the registry's, removed), the session removed by the \
             tick's second reconcile, the same write's answer, the config, the bootstrap)"
        );
    }

    /// The same equal config over a `config.toml` another program rewrote
    /// with another text before the watcher looked is refused the same way,
    /// the other program's file kept. The refusal keeps what it read for the
    /// flusher's tick, which takes the other text into the session; the
    /// same write then replaces it and writes the new bootstrap.
    #[tokio::test]
    async fn an_equal_config_over_a_file_rewritten_unseen_is_refused_until_the_tick_folds_it() {
        let (_cfg, root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let old_bootstrap = workspace.read_text("t/bootstrap.md").unwrap();
        let (page, _frames) = attach_page(&state, "t/config.toml").await;
        let session = Arc::clone(page.session());
        let epoch = session.epoch();
        let theirs = toml_of(&edited_config());
        std::fs::write(root.path().join("t/config.toml"), &theirs).unwrap();
        let body = briefed(write_body("t", &sample_config()), "A new brief.");
        let refused = write_answer(&state, "", body.clone()).await;
        let view = session.http_read_view();
        let at_refusal = (
            refusal_fields(&refused),
            workspace.read_text("t/config.toml").unwrap() == theirs,
            workspace.read_text("t/bootstrap.md").unwrap() == old_bootstrap,
            (view.content, view.authority_version),
        );
        state.doc_sessions.reconcile_pending(&workspace).await;
        let folded = session.http_read_view().content == theirs;
        let retried = write_answer(&state, "", body).await;
        assert_eq!(
            (
                at_refusal,
                folded,
                retried,
                workspace.read_text("t/config.toml").ok(),
                workspace.read_text("t/bootstrap.md").unwrap(),
            ),
            (
                (
                    unflushed_file("t/config.toml", 0, &epoch),
                    true,
                    true,
                    (toml_of(&sample_config()), 0),
                ),
                true,
                written(),
                Some(toml_of(&sample_config())),
                generate_bootstrap_md("t", &sample_config(), Some("A new brief.")),
            ),
            "((the refusal, the other program's config kept, the bootstrap as it was, the \
             session's text and version), the session holding the other text after the tick, \
             the same write's answer, the config, the bootstrap)"
        );
    }

    /// An equal config over a clean live session whose file holds its text
    /// is proved by the read and lands: the new bootstrap is written, and
    /// the config and the session are as they were.
    #[tokio::test]
    async fn an_equal_config_over_its_file_as_it_is_writes_the_new_bootstrap() {
        let (_cfg, _root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let (page, _frames) = attach_page(&state, "t/config.toml").await;
        let body = briefed(write_body("t", &sample_config()), "A new brief.");
        let answer = write_answer(&state, "", body).await;
        let view = page.session().http_read_view();
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").unwrap(),
                (view.content, view.authority_version),
                workspace.read_text("t/bootstrap.md").unwrap(),
            ),
            (
                written(),
                toml_of(&sample_config()),
                (toml_of(&sample_config()), 0),
                generate_bootstrap_md("t", &sample_config(), Some("A new brief.")),
            ),
            "(the answer, the config, the session's text and version, the bootstrap)"
        );
    }

    // ---- a config merged with a page's edits -------------------------------

    /// One push of `changes` from the page, a change set over its version
    /// 0, which makes the history the session holds a stored one.
    async fn page_pushes(
        page: &crate::path_gate::doc_sessions::DocAttachHandle,
        workspace: &Arc<Workspace>,
        changes: Value,
    ) {
        let update = crate::path_gate::doc_sessions::changes::UpdateJson {
            client_id: "c-page".into(),
            changes: serde_json::from_value(changes).unwrap(),
        };
        page.push(Ok(workspace), 0, None, vec![update])
            .await
            .expect("fixture: the page's push");
    }

    /// A team directory holding only a `config.toml` of `sample_config`,
    /// with a page attached to it whose push of `changes` the session holds
    /// unwritten. With the page and the config's text.
    async fn config_a_page_edited(
        state: &Arc<AppState>,
        workspace: &Arc<Workspace>,
        changes: impl FnOnce(&str) -> Value,
    ) -> (crate::path_gate::doc_sessions::DocAttachHandle, String) {
        let old = toml_of(&sample_config());
        workspace.write_text("t/config.toml", &old).unwrap();
        let (page, _frames) = attach_page(state, "t/config.toml").await;
        page_pushes(&page, workspace, changes(&old)).await;
        (page, old)
    }

    /// The stale refusal of a replaced `config.toml` whose merge its check
    /// refused, in [`refusal_fields`]: 409 `write_conflict` with no
    /// `Retry-After`, naming the file. Its version and history are the
    /// session's, which [`stale_versions`] reads.
    fn stale_config() -> (StatusCode, Option<String>, Value, Value) {
        (
            StatusCode::CONFLICT,
            None,
            json!("cannot write t/config.toml: file changed on disk since it was read"),
            json!("write_conflict"),
        )
    }

    /// The first four of [`refusal_fields`], and whether the version and
    /// history the body names are the session's.
    fn stale_reading(
        answer: &Answer,
        session: &crate::path_gate::doc_sessions::DocSession,
    ) -> ((StatusCode, Option<String>, Value, Value), bool) {
        let (status, retry, error, code, _, _) = refusal_fields(answer);
        let names_the_session = answer.2["current_authority_version"]
            == json!(session.http_read_view().authority_version)
            && answer.2["current_authority_epoch"] == json!(session.epoch());
        ((status, retry, error, code), names_the_session)
    }

    /// A page's edit that comments out the required `team_name`, merged
    /// into a write that changes `tab_group`, would save a config the team's
    /// own reader refuses: the check of the merged text refuses it, 409
    /// `write_conflict` naming the file. Nothing is applied: the session
    /// keeps the page's text and version, the file is as it was, no
    /// `bootstrap.md` is written, and the folders this write made go.
    #[tokio::test]
    async fn a_merged_config_a_page_broke_is_refused_with_the_folders_taken_back() {
        let (_cfg, root, state, workspace) = team_app();
        let (page, old) = config_a_page_edited(&state, &workspace, |old| {
            assert!(old.starts_with("team_name = "), "fixture: team_name first");
            json!([[0, "# "], old.len()])
        })
        .await;
        let before = page.session().http_read_view();
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        let after = page.session().http_read_view();
        assert_eq!(
            (
                stale_reading(&answer, page.session()),
                entries_in(&root.path().join("t")),
                workspace.read_text("t/config.toml").unwrap() == old,
                (after.content, after.authority_version),
            ),
            (
                (stale_config(), true),
                names(&["config.toml"]),
                true,
                (format!("# {old}"), before.authority_version),
            ),
            "(the refusal and whether it names the session's version, what the team directory \
             holds, the file as it was, the session's text and version)"
        );
    }

    /// A page's edit of any field the request did not change, merged into a
    /// write that changes `tab_group`, would save a config other than the one
    /// the bootstrap is generated from: refused the same way, with nothing
    /// applied, for the team's name and for a member's command. Each arm on
    /// a tenant of its own, every arm's reading compared at once.
    #[tokio::test]
    async fn a_merged_config_with_a_field_a_page_changed_is_refused() {
        let mut readings = Vec::new();
        let mut expected = Vec::new();
        for (field, after, insert) in [
            ("team_name", "team_name = \"", "peer-"),
            ("a member's command", "command = \"codex", " --peer"),
        ] {
            let (_cfg, root, state, workspace) = team_app();
            let (page, old) = config_a_page_edited(&state, &workspace, |old| {
                let at = old.find(after).expect("fixture: the field") + after.len();
                json!([at, [0, insert], old.len() - at])
            })
            .await;
            let edited = page.session().http_read_view().content;
            let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
            readings.push((
                field,
                stale_reading(&answer, page.session()),
                entries_in(&root.path().join("t")),
                workspace.read_text("t/config.toml").unwrap() == old,
                page.session().http_read_view().content == edited,
            ));
            expected.push((
                field,
                (stale_config(), true),
                names(&["config.toml"]),
                true,
                true,
            ));
        }
        assert_eq!(
            readings, expected,
            "per arm: (the field the page changed, the refusal and whether it names the \
             session's version, what the team directory holds, the file as it was, the \
             session's text as the page left it)"
        );
    }

    /// A page's comment, merged into a write that changes `tab_group`,
    /// leaves the config the write was asked for: the write lands with the
    /// comment kept beside its text, and the bootstrap is generated from
    /// that config.
    #[tokio::test]
    async fn a_comment_a_page_added_is_kept_in_the_written_config() {
        let (_cfg, root, state, workspace) = team_app();
        let comment = "# kept by the page\n";
        let (page, _old) = config_a_page_edited(&state, &workspace, |old| {
            json!([[0, comment.trim_end(), ""], old.len()])
        })
        .await;
        let answer = write_answer(&state, "", write_body("t", &edited_config())).await;
        let saved = format!("{comment}{}", toml_of(&edited_config()));
        assert_eq!(
            (
                answer,
                workspace.read_text("t/config.toml").unwrap(),
                read_team_config("t", |rel| workspace.read_text(rel)),
                page.session().http_read_view().content,
                workspace.read_text("t/bootstrap.md").unwrap(),
                entries_in(&root.path().join("t")),
            ),
            (
                written(),
                saved.clone(),
                Ok(edited_config()),
                saved,
                generate_bootstrap_md("t", &edited_config(), None),
                whole_team(),
            ),
            "(the answer, the config, the config as the team reads it, the session's text, the \
             bootstrap, what the team directory holds)"
        );
    }

    /// The check is `config.toml`'s alone: a page's edit of `bootstrap.md`
    /// over its stored history is merged into the regenerated bootstrap as
    /// a classic write's would be, and the write lands with both.
    #[tokio::test]
    async fn a_page_edit_of_the_bootstrap_is_merged_with_no_check() {
        let (_cfg, _root, state, workspace) = team_app();
        write_team_fixture(&workspace, "t", &sample_config(), None).unwrap();
        let note = "A note the page added.";
        let (page, _frames) = attach_page(&state, "t/bootstrap.md").await;
        let old = workspace.read_text("t/bootstrap.md").unwrap();
        page_pushes(&page, &workspace, json!([[0, note, ""], old.len()])).await;
        let body = briefed(write_body("t", &sample_config()), "A new brief.");
        let answer = write_answer(&state, "", body).await;
        let merged = format!(
            "{note}\n{}",
            generate_bootstrap_md("t", &sample_config(), Some("A new brief."))
        );
        assert_eq!(
            (
                answer,
                workspace.read_text("t/bootstrap.md").unwrap(),
                page.session().http_read_view().content,
            ),
            (written(), merged.clone(), merged),
            "(the answer, the bootstrap, the session's text)"
        );
    }

    /// The check is asked also of a config equal to the text the write
    /// merges from: over a stored history whose page changed nothing, the
    /// merged text is the write's own and the write lands; over a page that
    /// commented out `team_name`, the merged text is the page's and the
    /// write is refused, with nothing applied. Each arm on a tenant of its
    /// own, every arm's reading compared at once.
    #[tokio::test]
    async fn an_unchanged_config_lands_over_its_history_unless_a_page_broke_it() {
        let mut readings = Vec::new();

        let (_cfg, _root, state, workspace) = team_app();
        let old = toml_of(&sample_config());
        workspace.write_text("t/config.toml", &old).unwrap();
        let stat = workspace.stat("t/config.toml").unwrap();
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            "t/config.toml",
            old.as_bytes(),
            stat.mtime_ns,
            7,
        );
        let (_page, _frames) = attach_page(&state, "t/config.toml").await;
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        readings.push((
            "the page changed nothing",
            answer.0,
            workspace.read_text("t/config.toml").unwrap() == old,
            workspace.exists("t/bootstrap.md"),
        ));

        let (_cfg, _root, state, workspace) = team_app();
        let (_page, old) =
            config_a_page_edited(&state, &workspace, |old| json!([[0, "# "], old.len()])).await;
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        readings.push((
            "the page commented out team_name",
            answer.0,
            workspace.read_text("t/config.toml").unwrap() == old,
            workspace.exists("t/bootstrap.md"),
        ));

        assert_eq!(
            readings,
            vec![
                ("the page changed nothing", StatusCode::OK, true, true),
                (
                    "the page commented out team_name",
                    StatusCode::CONFLICT,
                    true,
                    false
                ),
            ],
            "per arm: (the page's edit, the write's status, the config as it was, a bootstrap \
             written)"
        );
    }

    // ---- folders a streamed write may still take back ----------------------

    /// The answer of a write the gate or a streamed write's folder holds
    /// off: 503 `path_busy` with `Retry-After`, in the gate's own words.
    fn busy() -> Answer {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1".to_string()),
            json!({ "error": "path busy", "code": "path_busy" }),
        )
    }

    type Chunks = tokio::sync::mpsc::UnboundedSender<Result<axum::body::Bytes, std::io::Error>>;

    /// A PUT of `uri` through the tenant's router whose body streams: its
    /// first chunk is sent, and the rest waits on the sender, which ends the
    /// body when dropped and cuts it with an error. The request runs on a
    /// task of its own, which answers its status.
    fn put_streaming(
        state: &Arc<AppState>,
        uri: &str,
    ) -> (Chunks, tokio::task::JoinHandle<StatusCode>) {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        let (chunks, arriving) = tokio::sync::mpsc::unbounded_channel();
        chunks
            .send(Ok(axum::body::Bytes::from_static(b"first chunk")))
            .unwrap();
        let stream = futures::stream::unfold(arriving, |mut arriving| async move {
            arriving.recv().await.map(|chunk| (chunk, arriving))
        });
        let request = Request::builder()
            .method("PUT")
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from_stream(stream))
            .unwrap();
        let router = crate::router(Arc::clone(state));
        let put = tokio::spawn(async move { router.oneshot(request).await.unwrap().status() });
        (chunks, put)
    }

    /// Whether `folder` holds a streamed write's stage with bytes in it. The
    /// size is read from the file, not its directory entry: Windows updates
    /// an entry's size lazily while the writer holds the file open.
    fn stages_a_body(folder: &Path) -> bool {
        std::fs::read_dir(folder).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                chan_workspace::fs_ops::is_atomic_write_temp_name(
                    &entry.file_name().to_string_lossy(),
                ) && std::fs::metadata(entry.path()).is_ok_and(|meta| meta.len() > 0)
            })
        })
    }

    /// The status of a streamed PUT once it has answered, within [`BOUND`].
    async fn put_answered(put: tokio::task::JoinHandle<StatusCode>) -> StatusCode {
        tokio::time::timeout(BOUND, put)
            .await
            .expect("the streamed write answers")
            .unwrap()
    }

    /// The folders a team at a directory is built on are every folder that
    /// is there below the root, from the top down to the directory or the
    /// deepest one above it, and each subfolder that is there, spelled as
    /// the gate's keys are: no root, no leading or trailing slash.
    #[test]
    fn the_folders_a_team_is_built_on_are_every_existing_one_spelled_as_keys() {
        let (_cfg, _root, workspace) = test_workspace();
        for folder in [
            "teams",
            "teams/a",
            "t",
            "t/tasks",
            "full",
            "full/team",
            "full/team/tasks",
            "full/team/journals",
            "full/team/followups",
        ] {
            workspace.create_dir(folder).unwrap();
        }
        let readings: Vec<_> = ["new", "t", "teams/a/b", "full/team"]
            .into_iter()
            .map(|dir| {
                (
                    dir,
                    team_folders(&workspace, dir).unwrap().existing_folders(dir),
                )
            })
            .collect();
        let expected = vec![
            ("new", vec![]),
            ("t", vec!["t".to_string(), "t/tasks".to_string()]),
            (
                "teams/a/b",
                vec!["teams".to_string(), "teams/a".to_string()],
            ),
            (
                "full/team",
                [
                    "full",
                    "full/team",
                    "full/team/tasks",
                    "full/team/journals",
                    "full/team/followups",
                ]
                .map(String::from)
                .to_vec(),
            ),
        ];
        assert_eq!(
            readings, expected,
            "per team directory: the folders it is built on"
        );
    }

    /// A team subfolder that a streamed write made and is still streaming
    /// into, and so may still take back, refuses the write, 503 `path_busy`,
    /// before anything is made: the write is never answered over a team
    /// whose `tasks` goes once the stream is cut. Once the cut write has
    /// taken its folder back, the same write builds the whole team.
    #[tokio::test]
    async fn a_subfolder_a_streamed_write_still_holds_refuses_the_write_before_anything_is_made() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t").unwrap();
        let team = root.path().join("t");
        let (chunks, put) = put_streaming(&state, "/api/fs/t/tasks/x.md");
        until("the streamed write's stage holding its first chunk", || {
            stages_a_body(&team.join("tasks"))
        })
        .await;
        let refused = write_answer(&state, "", write_body("t", &sample_config())).await;
        let at_refusal = entries_in(&team);
        chunks
            .send(Err(std::io::Error::other("the upload was cut")))
            .unwrap();
        let cut = put_answered(put).await;
        let after_the_cut = entries_in(&team);
        let retried = write_answer(&state, "", write_body("t", &sample_config())).await;
        assert_eq!(
            (
                refused,
                at_refusal,
                cut.is_success(),
                after_the_cut,
                retried,
                entries_in(&team),
            ),
            (
                busy(),
                names(&["tasks"]),
                false,
                names(&[]),
                written(),
                whole_team(),
            ),
            "(the answer while the stream holds tasks, what the team directory holds then, the \
             cut write's success, what the team directory holds after the cut, the same write's \
             answer, what the team directory holds then)"
        );
    }

    /// A folder above the team directory that a streamed write made and may
    /// still take back refuses the write the same way, with nothing made:
    /// the folder the team directory is made in, and one above that,
    /// another program having made the folder between them. Each arm on a
    /// tenant of its own, every arm's reading compared at once.
    #[tokio::test]
    async fn a_folder_above_the_team_a_streamed_write_still_holds_refuses_the_write() {
        let mut readings = Vec::new();
        let mut expected = Vec::new();
        for (arm, streamed, folder) in [
            ("the folder the team is made in", "teams/a/x.md", "teams/a"),
            ("a folder above that", "teams/x.md", "teams"),
        ] {
            let (_cfg, root, state, workspace) = team_app();
            if streamed == "teams/a/x.md" {
                workspace.create_dir("teams").unwrap();
            }
            let (chunks, put) = put_streaming(&state, &format!("/api/fs/{streamed}"));
            let held = root.path().join(folder);
            until("the streamed write's stage holding its first chunk", || {
                stages_a_body(&held)
            })
            .await;
            if folder == "teams" {
                std::fs::create_dir(root.path().join("teams/a")).unwrap();
            }
            let answer = write_answer(&state, "", write_body("teams/a/b", &sample_config())).await;
            readings.push((arm, answer, root.path().join("teams/a/b").exists()));
            expected.push((arm, busy(), false));
            drop(chunks);
            put_answered(put).await;
        }
        assert_eq!(
            readings, expected,
            "per arm: (the folder the stream holds, the write's answer, the team directory made)"
        );
    }

    /// A streamed write that lets its hold of a team subfolder go while the
    /// write looks at its folders, after the mark the write took before the
    /// look, refuses the write the same way, with nothing made: the look
    /// found the folder, which the cut write took back by the time the look
    /// ended.
    #[tokio::test]
    async fn a_streamed_write_that_lets_its_folder_go_during_the_look_refuses_the_write() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t").unwrap();
        let team = root.path().join("t");
        let (chunks, put) = put_streaming(&state, "/api/fs/t/tasks/x.md");
        until("the streamed write's stage holding its first chunk", || {
            stages_a_body(&team.join("tasks"))
        })
        .await;
        let (looked_tx, looked) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        write_step::set(workspace.root(), "t", write_step::At::Looked, move || {
            let _ = looked_tx.send(());
            let _ = released.recv_timeout(BOUND);
        });
        let write = tokio::spawn({
            let state = Arc::clone(&state);
            async move { write_answer(&state, "", write_body("t", &sample_config())).await }
        });
        tokio::time::timeout(BOUND, looked)
            .await
            .expect("the write looks at its folders under its admission")
            .unwrap();
        chunks
            .send(Err(std::io::Error::other("the upload was cut")))
            .unwrap();
        let cut = put_answered(put).await;
        let tasks_after_the_cut = team.join("tasks").exists();
        release.send(()).unwrap();
        let answer = tokio::time::timeout(BOUND, write)
            .await
            .expect("the write answers once let go")
            .unwrap();
        assert_eq!(
            (
                cut.is_success(),
                tasks_after_the_cut,
                answer,
                entries_in(&team)
            ),
            (false, false, busy(), names(&[])),
            "(the cut write's success, tasks there after the cut, the write's answer, what the \
             team directory holds)"
        );
    }

    /// A streamed write into a team subfolder that is there makes no folder
    /// and holds none: the write builds the team while the stream is still
    /// arriving, and the streamed file lands after it.
    #[tokio::test]
    async fn a_streamed_write_into_a_subfolder_that_is_there_leaves_the_write_free() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t").unwrap();
        workspace.create_dir("t/tasks").unwrap();
        let team = root.path().join("t");
        let (chunks, put) = put_streaming(&state, "/api/fs/t/tasks/x.md");
        until("the streamed write's stage holding its first chunk", || {
            stages_a_body(&team.join("tasks"))
        })
        .await;
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        drop(chunks);
        let streamed = put_answered(put).await;
        assert_eq!(
            (
                answer,
                entries_in(&team),
                streamed.is_success(),
                workspace.read_text("t/tasks/x.md").ok(),
            ),
            (
                written(),
                whole_team(),
                true,
                Some("first chunk".to_string())
            ),
            "(the write's answer while the stream arrives, what the team directory holds, the \
             streamed write's success, its file)"
        );
    }

    // ---- a facade write that may have published ---------------------------

    /// The guards of the folder sync faults a test's steps armed, kept until
    /// the test ends.
    #[cfg(unix)]
    type SyncFaults =
        Arc<std::sync::Mutex<Vec<chan_workspace::fs_ops::published_dir_sync_faults::FaultGuard>>>;

    /// Fail the sync of the team directory `t` that follows the publication
    /// of `rel`, armed in the job that puts `rel`, once the directory is
    /// there: the facade put the file and cannot say it is durable.
    #[cfg(unix)]
    fn fail_the_folder_sync_after(workspace: &Workspace, root: &Path, rel: &str) -> SyncFaults {
        let faults = SyncFaults::default();
        let (folder, armed) = (root.join("t"), Arc::clone(&faults));
        write_step::set(workspace.root(), rel, write_step::At::Publish, move || {
            let fault =
                chan_workspace::fs_ops::published_dir_sync_faults::fail_next(&folder).unwrap();
            armed.lock().unwrap().push(fault);
        });
        faults
    }

    /// The facade's error inside a refusal of `rel` whose sentence is
    /// `cannot write {rel}: {error}{tail}`, or `None` where it is another.
    fn facade_error(answer: &Answer, rel: &str, tail: &str) -> Option<String> {
        answer.2["error"]
            .as_str()?
            .strip_prefix(&format!("cannot write {rel}: "))?
            .strip_suffix(tail)
            .map(str::to_owned)
    }

    /// What [`a_config_whose_folder_sync_failed`] reads.
    #[cfg(unix)]
    type AfterAFailedSync = (
        StatusCode,
        Option<String>,
        bool,
        Option<String>,
        Option<Vec<String>>,
        crate::self_writes::SelfWriteOrigin,
    );

    /// What a write whose `config.toml` the facade put, and whose folder's
    /// sync then failed, answers and leaves, replaced or (`keep`) created
    /// where none was: the status, the `Retry-After`, whether the sentence
    /// names the file, the sync's failure and that the file may have been
    /// written, the config, what the team directory holds, and the note the
    /// requesting window's reservation left.
    #[cfg(unix)]
    async fn a_config_whose_folder_sync_failed(keep: bool) -> AfterAFailedSync {
        let (_cfg, root, state, workspace) = team_app();
        let _faults = fail_the_folder_sync_after(&workspace, root.path(), "t/config.toml");
        let body = keeping(write_body("t", &sample_config()), keep, false);
        let answer = write_answer(&state, "?w=w-team", body).await;
        (
            answer.0,
            answer.1.clone(),
            facade_error(&answer, "t/config.toml", " (file may have been written)")
                .is_some_and(|error| error.contains("injected directory sync failure")),
            workspace.read_text("t/config.toml").ok(),
            entries_in(&root.path().join("t")),
            state.self_writes.origin("t/config.toml"),
        )
    }

    /// The answer and the leavings [`a_config_whose_folder_sync_failed`]
    /// expects: 400 saying the file may have been written, the config in
    /// place with the team directory and every subfolder this write made,
    /// no `bootstrap.md`, and the reservation withdrawn.
    #[cfg(unix)]
    fn kept_after_a_failed_sync() -> AfterAFailedSync {
        (
            StatusCode::BAD_REQUEST,
            None,
            true,
            Some(toml_of(&sample_config())),
            names(&["config.toml", "followups", "journals", "tasks"]),
            crate::self_writes::SelfWriteOrigin::Unnoted,
        )
    }

    /// A replaced `config.toml` the facade put, whose folder's sync then
    /// failed, may be on the disk: the write stops there, 400 saying so,
    /// and takes back none of the folders it made.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_replaced_config_whose_folder_sync_failed_keeps_every_folder() {
        assert_eq!(
            a_config_whose_folder_sync_failed(false).await,
            kept_after_a_failed_sync(),
            "(status, Retry-After, the sentence names the sync and the file may be written, the \
             config, what the team directory holds, the reservation's note)"
        );
    }

    /// The same for a kept `config.toml` the write created where none was.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_created_config_whose_folder_sync_failed_keeps_every_folder() {
        assert_eq!(
            a_config_whose_folder_sync_failed(true).await,
            kept_after_a_failed_sync(),
            "(status, Retry-After, the sentence names the sync and the file may be written, the \
             config, what the team directory holds, the reservation's note)"
        );
    }

    /// A `bootstrap.md` the facade put once `config.toml` landed, whose
    /// folder's sync then failed, is refused saying it may have been written
    /// and naming the config that was: both files and every folder stay.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bootstrap_whose_folder_sync_failed_names_both_files_and_keeps_them() {
        let (_cfg, root, state, workspace) = team_app();
        let _faults = fail_the_folder_sync_after(&workspace, root.path(), "t/bootstrap.md");
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        assert_eq!(
            (
                (answer.0, answer.1.clone()),
                facade_error(
                    &answer,
                    "t/bootstrap.md",
                    " (file may have been written) (t/config.toml was written)"
                )
                .is_some_and(|error| error.contains("injected directory sync failure")),
                workspace.read_text("t/config.toml").ok(),
                workspace.read_text("t/bootstrap.md").ok(),
                entries_in(&root.path().join("t")),
            ),
            (
                (StatusCode::BAD_REQUEST, None),
                true,
                Some(toml_of(&sample_config())),
                Some(generate_bootstrap_md("t", &sample_config(), None)),
                whole_team(),
            ),
            "((status, Retry-After), the sentence names the sync, that the file may be written \
             and the config, the config, the bootstrap, what the team directory holds)"
        );
    }

    /// A `config.toml` the facade refused before it published anything, a
    /// folder at its name, applied nothing: 400 naming the file with no
    /// word of a file that may have been written, and the folders this
    /// write made go.
    #[tokio::test]
    async fn a_config_the_facade_refused_before_publishing_takes_back_the_folders() {
        let (_cfg, root, state, workspace) = team_app();
        workspace.create_dir("t").unwrap();
        workspace.create_dir("t/config.toml").unwrap();
        let answer = write_answer(&state, "", write_body("t", &sample_config())).await;
        let error = facade_error(&answer, "t/config.toml", "");
        assert_eq!(
            (
                (answer.0, answer.1.clone()),
                error.is_some(),
                error.is_some_and(|error| error.contains("may have been written")),
                entries_in(&root.path().join("t")),
                root.path().join("t/config.toml").is_dir(),
            ),
            (
                (StatusCode::BAD_REQUEST, None),
                true,
                false,
                names(&["config.toml"]),
                true,
            ),
            "((status, Retry-After), the sentence names the file, it says the file may have been \
             written, what the team directory holds, the folder at the config's name)"
        );
    }
}
