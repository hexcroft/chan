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
//! The write ([`write_team`]) and its typed operation live in [`crate::path_gate::team_config`]. The write route's handler is here: it refuses what it can judge alone, binds the checked write to its row's admit and answers what the operation answers. This module re-exports [`write_team`] under the name the control socket uses, and holds the config's checks, its read and the generated `bootstrap.md` and scripts.

use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_workspace::paths::strip_verbatim_prefix;
use chan_workspace::{Member, TeamConfig};
use serde::Deserialize;

use super::files::{FileRoot, MutationWindowQuery};
use crate::error::{err, err_state};
use crate::extract::{Json, Query};
use crate::path_gate::{endpoint, Row};
use crate::routes::run_blocking;
use crate::state::AppState;

pub(crate) use crate::path_gate::team_config::write_team;
// The control socket's tests, which run on unix only, write teams with it.
#[cfg(all(test, unix))]
pub(crate) use crate::path_gate::team_config::write_team_fixture;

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
    pub(crate) fn refuses_workspace_identity(&self) -> bool {
        self.root.is_some_and(|root| root != FileRoot::Workspace) || self.draft_id.is_some()
    }
}

/// The file routes' answer to a draft or filesystem identity on a workspace
/// mutation, which the write route answers too.
const WORKSPACE_IDENTITY_ONLY: &str =
    "draft and filesystem identities cannot be used through this workspace mutation";

/// `POST /api/team-config/write` - validate, then write the `{dir}/` tree,
/// `config.toml` and `bootstrap.md` as the tenant's operation
/// ([`TenantWorkspace::op_write_team_config`](crate::path_gate::TenantWorkspace::op_write_team_config))
/// on the checked write and the window an optional `?w=` names, bound to the
/// row's admit. A draft or filesystem identity, in the query or in the body,
/// is refused as the file routes refuse one, and so is a directory that is
/// empty or absolute, before the row is consumed: such a request admits
/// nothing and nothing is looked at.
/// 200 `{}` on success; 400 on bad dir / failed validation / a facade
/// failure; the gate's, a session's or the freeze's own status otherwise.
pub async fn api_team_config_write(
    row: Row<endpoint::PostTeamConfigWrite>,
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
    let write = TeamWrite {
        dir,
        config: payload.config,
        brief: payload.brief_content,
        keep_config: payload.keep_config,
        keep_bootstrap: payload.keep_bootstrap,
    };
    let window = window.window().map(str::to_owned);
    let written = state
        .workspace
        .op_write_team_config(&state, row.admit((write, window)))
        .await;
    match written {
        Ok(_) => Json(serde_json::json!({})).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

/// Up-front guard so a bad `dir` produces a clean 400 message instead
/// of a sandbox error deeper in the write path. The Workspace sandbox
/// already refuses `..` traversal, so we only reject empty + absolute
/// here. Returns the trimmed dir on success.
pub(crate) fn require_relative_dir(dir: &str) -> Result<String, String> {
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
pub(crate) fn member_agent(m: &Member) -> Option<&'static str> {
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
pub(crate) fn ansi_c_escape(s: &str) -> String {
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
