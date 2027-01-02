//! Coordinated desktop close-preflight state machines, wire types, admission
//! seals, shutdown coordination, destroy barriers, and Windows WebView2 flush
//! verification.
//!
//! Host-to-page preflight requests travel as DOM `CustomEvent`s via
//! `window.eval` so they require no Tauri event-listener ACL. Page-to-host
//! replies arrive through Tauri `invoke` commands validated against each
//! window's current `(native_incarnation, started_gen, document_id)` tuple.
//!
//! All state mutexes in this module are short leaf locks never held across
//! `.await`, `window.eval`, `run_on_main_thread`, or native dialogs. When both
//! `ShutdownCoordinator` and `WindowClaims` are required, callers acquire
//! `shutdown` before `window_claims`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Notify};
use uuid::Uuid;

/// Supported close-preflight bridge protocol version.
pub(crate) const CLOSE_PREFLIGHT_PROTOCOL_VERSION: u32 = 1;

/// Default bounded wait for boot support evidence on a remote workspace page.
pub(crate) const BOOT_EVIDENCE_WAIT_DEFAULT: Duration = Duration::from_millis(600);
/// Extended boot-evidence wait when a remote devserver reports an older version
/// hint; expiry still fails closed to unverified rather than bypassing.
pub(crate) const BOOT_EVIDENCE_WAIT_LEGACY_HINT: Duration = Duration::from_millis(1200);

/// Fast ACK budget for a visible, focused, non-minimized window.
pub(crate) const ACK_TIMEOUT_VISIBLE: Duration = Duration::from_millis(350);
/// Extended ACK budget for hidden, minimized, or backgrounded windows subject
/// to OS throttling.
pub(crate) const ACK_TIMEOUT_BACKGROUND: Duration = Duration::from_millis(1500);

/// Normal drain budget passed to the SPA during interactive or report-only
/// close preflight.
pub(crate) const NORMAL_DRAIN_MS: u64 = 2000;
/// Bounded drain budget passed to the SPA during CLI handoff disconnect/forget
/// so copy flush and IPC fit inside the CLI report budget.
pub(crate) const CLI_DRAIN_MS: u64 = 1000;

/// End-to-end wait for a page's drain and recovery-copy report.
pub(crate) const DRAIN_DEADLINE: Duration = Duration::from_millis(3000);
/// Bounded report wait for CLI handoff disconnect/forget.
pub(crate) const CLI_REPORT_DEADLINE: Duration = Duration::from_millis(1400);
/// Total pre-commit budget for CLI handoff disconnect/forget.
pub(crate) const CLI_TEARDOWN_BUDGET: Duration = Duration::from_millis(2200);

/// Finalize reply budget for a visible, focused, non-minimized window.
pub(crate) const FINALIZE_TIMEOUT_VISIBLE: Duration = Duration::from_millis(1500);
/// Finalize reply budget for a hidden, minimized, or backgrounded window.
pub(crate) const FINALIZE_TIMEOUT_BACKGROUND: Duration = Duration::from_millis(2500);

/// Host-side short commit lease paired with `PAGE_FREEZE_LEASE_MS` so the page
/// timer always sits at least one second past the host lease deadline.
pub(crate) const HOST_COMMIT_LEASE_MS: u64 = 5000;
/// Page-side short freeze lease used between freeze and discard when discard
/// still follows freeze.
pub(crate) const PAGE_FREEZE_LEASE_MS: u64 = 6000;
/// Commit window after the earliest disarm-short-lease prepare request is sent,
/// leaving generous headroom under `DEAD_HOST_BACKSTOP_MS`.
pub(crate) const BACKSTOP_COMMIT_WINDOW_MS: u64 = 15_000;
/// Long safety-net timer on the page after its short lease is disarmed, firing
/// only if the host dies without unloading the page or sending restore.
pub(crate) const DEAD_HOST_BACKSTOP_MS: u64 = 180_000;
/// Minimum remaining lease margin before a discard step requires renewal.
pub(crate) const LEASE_RENEW_HEADROOM_MARGIN_MS: u64 = 500;

/// Initial graceful-close wait on `DestroyBarrier` before falling back to
/// `destroy()`.
pub(crate) const DESTROY_BARRIER_CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Secondary wait on `DestroyBarrier` after fallback `destroy()`.
pub(crate) const DESTROY_BARRIER_FALLBACK_TIMEOUT: Duration = Duration::from_millis(500);
/// Primary wait for tracked WebView2 browser processes to exit cleanly.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WEBVIEW2_EXIT_TIMEOUT: Duration = Duration::from_millis(3000);
/// Secondary wait matching Chromium's default storage commit interval when a
/// WebView2 browser process remains alive past the primary timeout.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WEBVIEW2_STORAGE_FALLBACK_TIMEOUT: Duration = Duration::from_millis(5500);

/// Maximum times a multi-window preflight re-runs when the eligible window
/// inventory grows or reports newly protected buffers before commit.
pub(crate) const MAX_INVENTORY_RERUNS: usize = 2;

const UNKNOWN_EXISTENCE_MULTI_PREFIX: &str = "Could not verify whether ";
const UNKNOWN_EXISTENCE_MULTI_SUFFIX: &str =
    " have unsaved edits; if those windows hold device copies, those copies could not be removed automatically.";

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

// ---------------------------------------------------------------------------
// Deadline helpers
// ---------------------------------------------------------------------------

/// Compute the strictest active commit deadline from an optional CLI teardown
/// deadline and an optional post-disarm backstop deadline.
pub(crate) fn effective_commit_deadline(
    cli_deadline: Option<Instant>,
    backstop_commit_deadline: Option<Instant>,
) -> Option<Instant> {
    match (cli_deadline, backstop_commit_deadline) {
        (Some(cli), Some(backstop)) => Some(cli.min(backstop)),
        (Some(cli), None) => Some(cli),
        (None, backstop) => backstop,
    }
}

/// Clamp a phase timeout to the remaining time before `deadline`.
pub(crate) fn clamp_timeout_to_deadline(
    budget: Duration,
    deadline: Option<Instant>,
    now: Instant,
) -> Duration {
    match deadline {
        Some(limit) => budget.min(limit.saturating_duration_since(now)),
        None => budget,
    }
}

/// Select the ACK budget for a window's current visibility state.
pub(crate) fn ack_timeout_for_visibility(
    visible: bool,
    focused: bool,
    minimized: bool,
) -> Duration {
    if visible && focused && !minimized {
        ACK_TIMEOUT_VISIBLE
    } else {
        ACK_TIMEOUT_BACKGROUND
    }
}

/// Select the finalize reply budget for a window's current visibility state.
pub(crate) fn finalize_timeout_for_visibility(
    visible: bool,
    focused: bool,
    minimized: bool,
) -> Duration {
    if visible && focused && !minimized {
        FINALIZE_TIMEOUT_VISIBLE
    } else {
        FINALIZE_TIMEOUT_BACKGROUND
    }
}

/// Report whether the remaining short commit lease is too tight to complete a
/// discard finalize round-trip without renewing the lease first.
pub(crate) fn needs_lease_renewal(
    host_commit_deadline: Instant,
    finalize_timeout: Duration,
    now: Instant,
) -> bool {
    let required = finalize_timeout + Duration::from_millis(LEASE_RENEW_HEADROOM_MARGIN_MS);
    host_commit_deadline.saturating_duration_since(now) < required
}

/// Report whether `cli_deadline` still has at least `needed` remaining.
pub(crate) fn can_fit_phase_in_cli_deadline(
    cli_deadline: Option<Instant>,
    needed: Duration,
    now: Instant,
) -> bool {
    cli_deadline.is_none_or(|limit| limit.saturating_duration_since(now) >= needed)
}

#[cfg(test)]
tokio::task_local! {
    static TEST_BACKSTOP_COMMIT_WINDOW_MS: u64;
}

/// Override [`BACKSTOP_COMMIT_WINDOW_MS`] for the scoped async test future
/// without affecting any other test running concurrently in the same process.
#[cfg(test)]
pub(crate) async fn with_test_backstop_commit_window<F: std::future::Future>(
    ms: u64,
    fut: F,
) -> F::Output {
    TEST_BACKSTOP_COMMIT_WINDOW_MS.scope(ms, fut).await
}

/// Compute the backstop commit deadline from the earliest send time of any
/// prepare request carrying `deadHostBackstopMs`.
pub(crate) fn backstop_commit_deadline_from(earliest_disarm_sent: Instant) -> Instant {
    #[cfg(test)]
    let window_ms = TEST_BACKSTOP_COMMIT_WINDOW_MS
        .try_with(|ms| *ms)
        .unwrap_or(BACKSTOP_COMMIT_WINDOW_MS);
    #[cfg(not(test))]
    let window_ms = BACKSTOP_COMMIT_WINDOW_MS;
    earliest_disarm_sent + Duration::from_millis(window_ms)
}

/// Record the earliest send timestamp of any finalize request carrying
/// `deadHostBackstopMs` so the post-disarm commit window starts when the first
/// backstop-bearing request is dispatched.
pub(crate) fn record_backstop_send(
    earliest: &mut Option<Instant>,
    detail: &ClosePreflightFinalizeDetail,
    sent_at: Instant,
) {
    if detail.dead_host_backstop_ms.is_some() {
        *earliest = Some(earliest.map_or(sent_at, |prev| prev.min(sent_at)));
    }
}

// ---------------------------------------------------------------------------
// Canonical wire types
// ---------------------------------------------------------------------------

/// Return value of `close_preflight_register`, shared across desktop and
/// mobile. Desktop populates zeroed recovery fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageBridgeRegistration {
    pub replacement_generation: u64,
    pub latest_ready_sequence: Option<u64>,
}

/// Host gesture being preflighted on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosePreflightAction {
    Hide,
    Close,
    Quit,
    RestartUpdate,
    Detach,
    Disconnect,
    SwitchComputers,
    SwitchWindow,
    Reload,
}

/// Execution mode for `chan:close-preflight`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosePreflightMode {
    Interactive,
    ReportOnly,
    /// Reserved strictly for authorized forced removals (`--force`).
    ///
    /// Under `DrainOnly`, unverified and `SettledInert` windows proceed
    /// without `freeze_and_verify` (still latching keep-promised flush
    /// tracking), while healthy responsive windows still run
    /// `freeze_and_verify` for copy-fence proof.
    DrainOnly,
}

/// Active transfer status reported by the host in `chan:close-preflight`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveTransferKind {
    #[default]
    None,
    Local,
    Remote,
}

/// Payload for DOM `CustomEvent('chan:close-preflight', { detail })`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosePreflightEventDetail {
    pub request_id: String,
    pub document_id: Option<String>,
    pub action: ClosePreflightAction,
    pub mode: ClosePreflightMode,
    pub drain_ms: u64,
    pub active_transfer: ActiveTransferKind,
}

/// Per-tab snapshot reported by the SPA for prepare verification and fenced
/// discard keyed by `tab_lifetime_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosePreflightTabToken {
    pub tab_id: String,
    pub tab_lifetime_id: String,
    pub local_edit_revision: u64,
    #[serde(default)]
    pub copy_id: Option<String>,
    #[serde(default)]
    pub storage_key: Option<String>,
    #[serde(default)]
    pub revision: u64,
    pub needs_copy: bool,
}

/// Parsed interactive decision from a `ClosePreflightReport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClosePreflightDecision {
    Clean,
    KeepOnDevice,
    Discard,
    Cancel,
}

/// Payload sent by the SPA through `close_preflight_report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosePreflightReport {
    pub request_id: String,
    pub document_id: String,
    pub phase: String,
    pub window_title: String,
    pub unconfirmed_count: usize,
    pub all_copies_stored: bool,
    #[serde(default)]
    pub copy_failure_reasons: Vec<String>,
    #[serde(default)]
    pub tab_names: Vec<String>,
    #[serde(default)]
    pub tabs: Vec<ClosePreflightTabToken>,
    pub document_edit_revision: u64,
    #[serde(default)]
    pub decision: Option<String>,
}

impl ClosePreflightReport {
    /// Whether this report signals that an interactive in-page prompt is open.
    pub(crate) fn is_asking(&self) -> bool {
        self.phase == "asking"
    }

    /// Parse the optional wire decision token.
    pub(crate) fn parsed_decision(&self) -> Option<ClosePreflightDecision> {
        match self.decision.as_deref() {
            Some("clean") => Some(ClosePreflightDecision::Clean),
            Some("keep_on_device") => Some(ClosePreflightDecision::KeepOnDevice),
            Some("discard") => Some(ClosePreflightDecision::Discard),
            Some("cancel") => Some(ClosePreflightDecision::Cancel),
            _ => None,
        }
    }

    /// Validate phase, mode, decision, and copy-storage invariants. Any failure
    /// causes the host to classify the window as unverified rather than
    /// proceeding silently.
    pub(crate) fn validate(&self, mode: ClosePreflightMode) -> Result<(), String> {
        match self.phase.as_str() {
            "asking" => {
                if mode != ClosePreflightMode::Interactive {
                    return Err(format!("phase 'asking' is invalid for mode {mode:?}"));
                }
                if self.decision.is_some() {
                    return Err("phase 'asking' must not carry a decision".to_string());
                }
                Ok(())
            }
            "done" => match mode {
                ClosePreflightMode::Interactive => {
                    let decision = self.parsed_decision().ok_or_else(|| {
                        format!(
                            "invalid or missing interactive decision {:?}",
                            self.decision
                        )
                    })?;
                    if decision == ClosePreflightDecision::KeepOnDevice
                        && self.unconfirmed_count > 0
                        && !self.all_copies_stored
                    {
                        return Err(
                            "keep_on_device decision reported without stored recovery copies"
                                .to_string(),
                        );
                    }
                    if decision == ClosePreflightDecision::Clean && self.unconfirmed_count > 0 {
                        return Err(
                            "clean decision reported with unconfirmed edits remaining".to_string()
                        );
                    }
                    Ok(())
                }
                ClosePreflightMode::ReportOnly | ClosePreflightMode::DrainOnly => {
                    if self.decision.is_some() {
                        return Err(format!(
                            "non-interactive mode {mode:?} must not carry a decision"
                        ));
                    }
                    Ok(())
                }
            },
            other => Err(format!("unknown close-preflight report phase {other:?}")),
        }
    }

    /// Derive `expectedProtectedTabLifetimeIds` directly from the protected
    /// tabs listed in this report.
    pub(crate) fn expected_protected_tab_lifetime_ids(&self) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|tab| tab.needs_copy)
            .map(|tab| tab.tab_lifetime_id.clone())
            .collect()
    }

    /// Convert all reported tabs into `VerifiedTarget` entries for
    /// `freeze_and_verify`.
    pub(crate) fn target_tokens(&self) -> Vec<VerifiedTarget> {
        self.tabs.iter().map(VerifiedTarget::from).collect()
    }
}

/// Verified per-tab identity echoed between freeze and discard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedTarget {
    pub tab_id: String,
    pub tab_lifetime_id: String,
    pub local_edit_revision: u64,
    #[serde(default)]
    pub copy_id: Option<String>,
    #[serde(default)]
    pub storage_key: Option<String>,
    #[serde(default)]
    pub revision: u64,
}

impl From<&ClosePreflightTabToken> for VerifiedTarget {
    fn from(token: &ClosePreflightTabToken) -> Self {
        Self {
            tab_id: token.tab_id.clone(),
            tab_lifetime_id: token.tab_lifetime_id.clone(),
            local_edit_revision: token.local_edit_revision,
            copy_id: token.copy_id.clone(),
            storage_key: token.storage_key.clone(),
            revision: token.revision,
        }
    }
}

/// Finalization action sent through DOM `CustomEvent('chan:close-preflight-finalize')`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalizeAction {
    FreezeAndVerify,
    CommitDiscard,
    RenewLease,
    CommitPoint,
    Resume,
    ResumeAndRestore,
}

/// Intent carried by `freeze_and_verify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalizeIntent {
    KeepOnDevice,
    Discard,
}

/// Canonical status strings returned through `close_preflight_finalized`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalizeStatus {
    FrozenOk,
    DiscardedOk,
    LeaseRenewed,
    ResumedOk,
    Stale,
    NewlyProtected,
    CopyUnavailable,
    RemoveFailed,
    Error,
}

/// Payload for DOM `CustomEvent('chan:close-preflight-finalize', { detail })`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosePreflightFinalizeDetail {
    pub operation_id: String,
    pub request_id: String,
    pub document_id: String,
    pub action: FinalizeAction,
    /// The `requestId` of the preflight report a `freeze_and_verify` acts on,
    /// or the decision id of a local close gate. The page matches a freeze
    /// only through it, so every other action omits it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent: Option<FinalizeIntent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disarm_short_lease: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dead_host_backstop_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_document_edit_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_protected_tab_lifetime_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<VerifiedTarget>>,
}

impl ClosePreflightFinalizeDetail {
    /// Build a `freeze_and_verify` request. Always carries `dead_host_backstop_ms`
    /// so even a discard request whose targets already synced cleanly can disarm
    /// its short lease immediately.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn freeze_and_verify(
        operation_id: String,
        request_id: String,
        report_request_id: String,
        document_id: String,
        intent: FinalizeIntent,
        disarm_short_lease: bool,
        expected_document_edit_revision: u64,
        expected_protected_tab_lifetime_ids: Vec<String>,
        targets: Vec<VerifiedTarget>,
    ) -> Self {
        Self {
            operation_id,
            request_id,
            document_id,
            action: FinalizeAction::FreezeAndVerify,
            report_request_id: Some(report_request_id),
            intent: Some(intent),
            disarm_short_lease: Some(disarm_short_lease),
            lease_ms: Some(PAGE_FREEZE_LEASE_MS),
            dead_host_backstop_ms: Some(DEAD_HOST_BACKSTOP_MS),
            expected_document_edit_revision: Some(expected_document_edit_revision),
            expected_protected_tab_lifetime_ids: Some(expected_protected_tab_lifetime_ids),
            targets: Some(targets),
        }
    }

    /// Build a `commit_discard` request carrying `dead_host_backstop_ms` and
    /// disarming the short freeze lease before the page replies.
    pub(crate) fn commit_discard(
        operation_id: String,
        request_id: String,
        document_id: String,
        expected_document_edit_revision: u64,
        targets: Vec<VerifiedTarget>,
    ) -> Self {
        Self {
            operation_id,
            request_id,
            document_id,
            action: FinalizeAction::CommitDiscard,
            report_request_id: None,
            intent: None,
            disarm_short_lease: Some(true),
            lease_ms: None,
            dead_host_backstop_ms: Some(DEAD_HOST_BACKSTOP_MS),
            expected_document_edit_revision: Some(expected_document_edit_revision),
            expected_protected_tab_lifetime_ids: None,
            targets: Some(targets),
        }
    }

    /// Build an explicit `renew_lease` request for a frozen discard target.
    pub(crate) fn renew_lease(
        operation_id: String,
        request_id: String,
        document_id: String,
    ) -> Self {
        Self {
            operation_id,
            request_id,
            document_id,
            action: FinalizeAction::RenewLease,
            report_request_id: None,
            intent: None,
            disarm_short_lease: None,
            lease_ms: Some(PAGE_FREEZE_LEASE_MS),
            dead_host_backstop_ms: None,
            expected_document_edit_revision: None,
            expected_protected_tab_lifetime_ids: None,
            targets: None,
        }
    }

    /// Build an informational one-way `commit_point` notification. Correctness
    /// never depends on its delivery because the page disarmed its short lease
    /// before replying `short_lease_disarmed: true`.
    pub(crate) fn commit_point(
        operation_id: String,
        request_id: String,
        document_id: String,
    ) -> Self {
        Self {
            operation_id,
            request_id,
            document_id,
            action: FinalizeAction::CommitPoint,
            report_request_id: None,
            intent: None,
            disarm_short_lease: None,
            lease_ms: None,
            dead_host_backstop_ms: Some(DEAD_HOST_BACKSTOP_MS),
            expected_document_edit_revision: None,
            expected_protected_tab_lifetime_ids: None,
            targets: None,
        }
    }

    /// Build a `resume_and_restore` request that clears discard fences,
    /// re-stores protected copies, cancels the dead-host backstop, and lifts
    /// freeze.
    pub(crate) fn resume_and_restore(
        operation_id: String,
        request_id: String,
        document_id: String,
    ) -> Self {
        Self {
            operation_id,
            request_id,
            document_id,
            action: FinalizeAction::ResumeAndRestore,
            report_request_id: None,
            intent: None,
            disarm_short_lease: None,
            lease_ms: None,
            dead_host_backstop_ms: None,
            expected_document_edit_revision: None,
            expected_protected_tab_lifetime_ids: None,
            targets: None,
        }
    }
}

/// Reply delivered through `close_preflight_finalized`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosePreflightFinalized {
    pub operation_id: String,
    pub request_id: String,
    pub document_id: String,
    pub status: FinalizeStatus,
    /// Fails closed to `false` when omitted so an older or incomplete reply
    /// cannot enter the atomic commit gate.
    #[serde(default)]
    pub short_lease_disarmed: bool,
    #[serde(default)]
    pub verified_targets: Vec<VerifiedTarget>,
    #[serde(default)]
    pub updated_report: Option<ClosePreflightReport>,
    #[serde(default)]
    pub reasons: Vec<String>,
}

impl ClosePreflightFinalized {
    /// Whether the page rejected an out-of-operation discard or lease renewal
    /// because it is not currently frozen for this operation.
    pub(crate) fn is_not_frozen_error(&self) -> bool {
        self.status == FinalizeStatus::Error && self.reasons.iter().any(|r| r == "not-frozen")
    }

    /// Whether the page refused discard because lock-doubt protection is armed.
    pub(crate) fn is_in_doubt_failure(&self) -> bool {
        self.status == FinalizeStatus::RemoveFailed && self.reasons.iter().any(|r| r == "in-doubt")
    }

    /// Whether this reply proves the target is frozen/fenced with its short
    /// lease disarmed and ready for the atomic commit gate.
    #[cfg(test)]
    pub(crate) fn is_ready_for_commit(&self) -> bool {
        matches!(
            self.status,
            FinalizeStatus::FrozenOk | FinalizeStatus::DiscardedOk
        ) && self.short_lease_disarmed
    }
}

/// Outcome returned by `request_tmux_detach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TmuxDetachOutcome {
    Detached,
    Cancelled,
}

/// Answer of `hide_window_from_close_confirm`, serialized as a bare string so
/// the page tells a window that stays live from one that departs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HideConfirmOutcome {
    /// Nothing hid: the window has no live watcher view and stays open.
    KeptOpen,
    /// The window hid with its page alive.
    HiddenLive,
    /// The window was buried or its tmux connection detached; its page goes.
    Departing,
    /// The decision, the window or its consequence changed since the page
    /// asked; nothing hid.
    Stale,
    /// The user cancelled the tmux detach the hide handed over to.
    Cancelled,
}

/// The proof a page asks native to collect before a destructive local close
/// or hide: what native's `freeze_and_verify` names on that page.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalFinalizeArgs {
    pub(crate) document_id: String,
    pub(crate) intent: FinalizeIntent,
    pub(crate) expected_document_edit_revision: u64,
    pub(crate) expected_protected_tab_lifetime_ids: Vec<String>,
    pub(crate) targets: Vec<VerifiedTarget>,
}

/// Outcome returned by desktop `reload_window` (wire-identical to mobile leave
/// outcomes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LeaveOutcome {
    Navigated,
    StayedOnPage { reason: String },
}

/// Outcome returned asynchronously by launcher `restart_desktop_after_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum UpdateRestartOutcome {
    Proceeding,
    Cancelled,
    Busy,
}

/// Native consequence of hiding a window evaluated at admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HideConsequence {
    /// WebView stays alive and hidden in place (`w.hide()`); skip freeze and
    /// discard so editors keep saving and stay in later destructive inventories.
    LiveInPlace,
    /// Watcher view is absent so burying is a no-op that leaves the window
    /// open; return early before `bury_window_now` and skip freeze/discard.
    NoOpKeptOpen,
    /// Hiding tears down the native WebView (or detaches the last tmux window);
    /// run full edit-aware preflight.
    DestructiveTeardown,
}

/// Classify a desktop hide gesture by its real native consequence.
///
/// Missing watcher view on a `lib-*` window takes strict precedence over a
/// stale active-transfer bit so a kept window after control-script exit never
/// enters transfer-hide or destructive teardown.
pub(crate) fn classify_hide_consequence(
    label: &str,
    has_live_watcher_view: bool,
    has_remote_active_transfer: bool,
    triggers_last_tmux_detach: bool,
) -> HideConsequence {
    if triggers_last_tmux_detach {
        return HideConsequence::DestructiveTeardown;
    }
    if label.starts_with("control-terminal-") {
        return HideConsequence::LiveInPlace;
    }
    if label.starts_with("lib-") {
        if !has_live_watcher_view {
            return HideConsequence::NoOpKeptOpen;
        }
        if has_remote_active_transfer {
            return HideConsequence::LiveInPlace;
        }
        return HideConsequence::DestructiveTeardown;
    }
    HideConsequence::DestructiveTeardown
}

/// What the close-confirm overlay's Hide does to a window, as a native close
/// decision tells the page before it offers Hide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HideClassification {
    /// The window has no live watcher view, so the hide leaves it open.
    KeptOpen,
    /// The window hides with its page alive: a control terminal, or a remote
    /// window with a transfer running.
    HiddenLive,
    /// The hide buries the window and its page goes.
    Departing,
    /// The window is its tmux connection's last shown one, so the hide hands
    /// over to the connection's aggregate detach.
    DetachTmux,
}

impl HideClassification {
    /// The page-facing reading of `consequence`. A last tmux detach is its own
    /// class because the host, not this page, owns that departure.
    pub(crate) fn of(consequence: HideConsequence, triggers_last_tmux_detach: bool) -> Self {
        if triggers_last_tmux_detach {
            return Self::DetachTmux;
        }
        match consequence {
            HideConsequence::NoOpKeptOpen => Self::KeptOpen,
            HideConsequence::LiveInPlace => Self::HiddenLive,
            HideConsequence::DestructiveTeardown => Self::Departing,
        }
    }
}

// ---------------------------------------------------------------------------
// Document support, incarnation tracking, and pending waiter registry
// ---------------------------------------------------------------------------

/// Per-navigation monotonic bridge capability state for one desktop window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DocumentSupport {
    Unregistered,
    /// Strictly remote-only: observed `native_vocabulary(None)` for this
    /// committed navigation.
    LegacyBootIpc,
    /// Observed `native_vocabulary(Some(version))` for this committed
    /// navigation.
    ProtocolDeclared(u32),
    /// Observed `close_preflight_register` for this committed navigation.
    Registered {
        document_id: String,
        protocol_version: u32,
    },
    /// Contradictory capability messages arrived within one navigation; always
    /// fails closed to unverified.
    ConflictUnverified,
    /// A committed or uncertain departure cannot resume. Only a new
    /// navigation can register a writable document again.
    SettledInert,
}

/// Reload preflight policy for desktop `reload_window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReloadPreflightPolicy {
    /// Run interactive reload preflight on a current SPA.
    RunPreflight,
    /// Allow `Cmd+R` rescue reload on unregistered or legacy pages.
    BypassToReload,
    /// Fail closed when the navigation reported conflicting bridge signals.
    FailClosedConflict,
}

/// Decide how desktop `reload_window` handles `support`.
pub(crate) fn reload_preflight_policy(support: &DocumentSupport) -> ReloadPreflightPolicy {
    match support {
        DocumentSupport::Registered { .. } | DocumentSupport::ProtocolDeclared(_) => {
            ReloadPreflightPolicy::RunPreflight
        }
        DocumentSupport::ConflictUnverified | DocumentSupport::SettledInert => {
            ReloadPreflightPolicy::FailClosedConflict
        }
        DocumentSupport::Unregistered | DocumentSupport::LegacyBootIpc => {
            ReloadPreflightPolicy::BypassToReload
        }
    }
}

/// Surface classification used with `DocumentSupport` to decide whether a
/// window bypasses preflight, participates, or fails closed to unverified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSurfaceClass {
    /// Static non-editable surface (`about`, `connecting.html`).
    ExcludedStatic,
    /// `control-terminal-*` or `terminal-exec`: participates once registered or
    /// protocol-declared, and bypasses when unregistered.
    ControlOrTerminalExec,
    /// Local embedded workspace (`local::*`).
    LocalWorkspace,
    /// Remote devserver workspace (`lib-*::*`).
    RemoteWorkspace,
}

/// Reason a current or unknown window could not be verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnverifiedReason {
    BootingOrHung,
    ConflictingSupport,
    SettledInert,
    AckTimeout,
    DrainTimeout,
    EvalError(String),
    InvalidReport(String),
    NavigationChanged,
}

impl UnverifiedReason {
    /// Human-readable short reason suitable for fallback prompt text.
    pub(crate) fn description(&self) -> String {
        match self {
            Self::BootingOrHung => "page did not finish registering".to_string(),
            Self::SettledInert => "the previous close left the document read-only".to_string(),
            Self::ConflictingSupport => "conflicting bridge state".to_string(),
            Self::AckTimeout => "page did not respond in time".to_string(),
            Self::DrainTimeout => "saving did not finish in time".to_string(),
            Self::EvalError(err) => format!("dispatch failed: {err}"),
            Self::InvalidReport(err) => format!("invalid report: {err}"),
            Self::NavigationChanged => "page reloaded or closed".to_string(),
        }
    }
}

/// Result of classifying a window's bridge support before dispatching
/// `chan:close-preflight`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SupportClassification {
    /// Non-editable excluded surface or verified older remote SPA.
    UnsupportedOlder,
    /// Current bridge-capable document ready for preflight dispatch.
    Current {
        native_incarnation: u64,
        started_gen: u64,
        document_id: Option<String>,
    },
    /// Window could not be verified and must not be closed silently.
    Unverified(UnverifiedReason),
}

/// Point-in-time snapshot of one window's incarnation and navigation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowDocSnapshot {
    pub label: String,
    pub native_incarnation: u64,
    pub dispatch_gen: u64,
    pub started_gen: u64,
    pub support: DocumentSupport,
}

/// Reason an in-flight waiter aborted before producing a valid page reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WaiterAbort {
    NavigationChanged,
    InvalidReport(String),
}

/// Parse leading `<major>.<minor>` segments and report whether `version` is
/// strictly older than `0.140`.
///
/// Prereleases of `0.140` (`0.140.0-rc0`, `0.140.0-dev`) compare as `false`
/// (current). Used strictly as a boot-wait hint, never as standalone proof to
/// skip verification.
pub(crate) fn is_older_than_0_140(version: Option<&str>) -> Option<bool> {
    let raw = version?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut parts = raw.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor_part = parts.next()?;
    let minor_len = minor_part
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if minor_len == 0 {
        return None;
    }
    let trailing = &minor_part[minor_len..];
    if !trailing.is_empty() && !trailing.starts_with('-') && !trailing.starts_with('+') {
        return None;
    }
    let minor: u64 = minor_part[..minor_len].parse().ok()?;
    Some((major, minor) < (0, 140))
}

struct WindowDocState {
    native_incarnation: u64,
    dispatch_gen: u64,
    started_gen: u64,
    support: DocumentSupport,
    support_notify: Arc<Notify>,
}

struct PendingReportEntry {
    label: String,
    native_incarnation: u64,
    started_gen: u64,
    expected_document_id: Option<String>,
    mode: ClosePreflightMode,
    ack_tx: Option<oneshot::Sender<Result<String, WaiterAbort>>>,
    asking_tx: Option<oneshot::Sender<ClosePreflightReport>>,
    done_tx: Option<oneshot::Sender<Result<ClosePreflightReport, WaiterAbort>>>,
}

struct PendingFinalizeEntry {
    label: String,
    native_incarnation: u64,
    started_gen: u64,
    operation_id: String,
    document_id: String,
    tx: Option<oneshot::Sender<Result<ClosePreflightFinalized, WaiterAbort>>>,
}

#[derive(Default)]
struct RegistryInner {
    windows: HashMap<String, WindowDocState>,
    pending_reports: HashMap<String, PendingReportEntry>,
    pending_finalizes: HashMap<String, PendingFinalizeEntry>,
}

impl RegistryInner {
    fn retire_waiters_for(&mut self, label: &str, incarnation: Option<u64>) {
        let report_ids: Vec<String> = self
            .pending_reports
            .iter()
            .filter(|(_, entry)| {
                entry.label == label
                    && incarnation.is_none_or(|inc| entry.native_incarnation == inc)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in report_ids {
            if let Some(mut entry) = self.pending_reports.remove(&id) {
                if let Some(tx) = entry.ack_tx.take() {
                    let _ = tx.send(Err(WaiterAbort::NavigationChanged));
                }
                if let Some(tx) = entry.done_tx.take() {
                    let _ = tx.send(Err(WaiterAbort::NavigationChanged));
                }
            }
        }

        let finalize_ids: Vec<String> = self
            .pending_finalizes
            .iter()
            .filter(|(_, entry)| {
                entry.label == label
                    && incarnation.is_none_or(|inc| entry.native_incarnation == inc)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in finalize_ids {
            if let Some(mut entry) = self.pending_finalizes.remove(&id) {
                if let Some(tx) = entry.tx.take() {
                    let _ = tx.send(Err(WaiterAbort::NavigationChanged));
                }
            }
        }
    }
}

/// Process-wide table of per-window incarnations, navigation generations,
/// document bridge support, and pending preflight/finalize waiters.
#[derive(Clone, Default)]
pub(crate) struct ClosePreflightRegistry {
    next_incarnation: Arc<AtomicU64>,
    inner: Arc<Mutex<RegistryInner>>,
}

/// RAII handle for one pending report waiter; removes the entry on drop.
pub(crate) struct PreflightWaiterHandle {
    pub(crate) request_id: String,
    pub(crate) ack_rx: oneshot::Receiver<Result<String, WaiterAbort>>,
    pub(crate) asking_rx: oneshot::Receiver<ClosePreflightReport>,
    pub(crate) done_rx: oneshot::Receiver<Result<ClosePreflightReport, WaiterAbort>>,
    inner: Arc<Mutex<RegistryInner>>,
}

impl Drop for PreflightWaiterHandle {
    fn drop(&mut self) {
        let mut inner = lock_or_recover(&self.inner);
        inner.pending_reports.remove(&self.request_id);
    }
}

/// RAII handle for one pending finalize waiter; removes the entry on drop.
pub(crate) struct FinalizeWaiterHandle {
    pub(crate) request_id: String,
    pub(crate) rx: oneshot::Receiver<Result<ClosePreflightFinalized, WaiterAbort>>,
    inner: Arc<Mutex<RegistryInner>>,
}

impl Drop for FinalizeWaiterHandle {
    fn drop(&mut self) {
        let mut inner = lock_or_recover(&self.inner);
        inner.pending_finalizes.remove(&self.request_id);
    }
}

impl ClosePreflightRegistry {
    /// Reserve a fresh non-zero incarnation for `label` BEFORE constructing
    /// `WebviewWindowBuilder` so early page-load and destroy callbacks bind to
    /// this exact native surface.
    pub(crate) fn reserve_incarnation(&self, label: &str) -> u64 {
        let incarnation = self.next_incarnation.fetch_add(1, Ordering::Relaxed) + 1;
        let old_notify = {
            let mut inner = lock_or_recover(&self.inner);
            inner.retire_waiters_for(label, None);
            let old = inner.windows.insert(
                label.to_string(),
                WindowDocState {
                    native_incarnation: incarnation,
                    dispatch_gen: 0,
                    started_gen: 0,
                    support: DocumentSupport::Unregistered,
                    support_notify: Arc::new(Notify::new()),
                },
            );
            old.map(|state| state.support_notify)
        };
        if let Some(notify) = old_notify {
            notify.notify_waiters();
        }
        incarnation
    }

    /// Release a reserved incarnation if `WebviewWindowBuilder::build()` failed
    /// before the window existed.
    pub(crate) fn release_incarnation(&self, label: &str, incarnation: u64) -> bool {
        let removed = {
            let mut inner = lock_or_recover(&self.inner);
            let matches = inner
                .windows
                .get(label)
                .is_some_and(|state| state.native_incarnation == incarnation);
            if !matches {
                return false;
            }
            inner.retire_waiters_for(label, Some(incarnation));
            inner.windows.remove(label)
        };
        if let Some(state) = removed {
            state.support_notify.notify_waiters();
            true
        } else {
            false
        }
    }

    /// Highest incarnation reserved so far, including in-progress native builds.
    pub(crate) fn incarnation_watermark(&self) -> u64 {
        self.next_incarnation.load(Ordering::Relaxed)
    }

    /// Read the active incarnation for `label`.
    pub(crate) fn current_incarnation(&self, label: &str) -> Option<u64> {
        let inner = lock_or_recover(&self.inner);
        inner.windows.get(label).map(|s| s.native_incarnation)
    }

    /// Snapshot `label`'s incarnation, generations, and document support.
    pub(crate) fn snapshot_window(&self, label: &str) -> Option<WindowDocSnapshot> {
        let inner = lock_or_recover(&self.inner);
        inner.windows.get(label).map(|state| WindowDocSnapshot {
            label: label.to_string(),
            native_incarnation: state.native_incarnation,
            dispatch_gen: state.dispatch_gen,
            started_gen: state.started_gen,
            support: state.support.clone(),
        })
    }

    /// Retire just the page that disarmed its short lease. Its eventual
    /// owner reply can arrive after the label has been reused.
    pub(crate) fn settle_inert(&self, target: &PreparedTarget) {
        let notify = {
            let mut inner = lock_or_recover(&self.inner);
            let notify = {
                let Some(page) = inner.windows.get_mut(&target.label) else {
                    return;
                };
                let same_nav = page.native_incarnation == target.native_incarnation
                    && page.started_gen == target.started_gen;
                let matching_support = match &page.support {
                    DocumentSupport::Registered { document_id, .. } => {
                        document_id == &target.document_id
                    }
                    DocumentSupport::ProtocolDeclared(_) => true,
                    _ => false,
                };
                if !same_nav || !matching_support {
                    return;
                }
                page.support = DocumentSupport::SettledInert;
                Arc::clone(&page.support_notify)
            };
            inner.retire_waiters_for(&target.label, Some(target.native_incarnation));
            notify
        };
        notify.notify_waiters();
    }

    /// Record a navigation, retarget, or reload dispatch that succeeded.
    ///
    /// Advances `dispatch_gen` ONLY while retaining `started_gen` and
    /// `DocumentSupport` until `PageLoadEvent::Started` proves the outgoing
    /// document was actually replaced.
    pub(crate) fn on_navigation_dispatched(
        &self,
        label: &str,
        expected_incarnation: Option<u64>,
    ) -> bool {
        let mut inner = lock_or_recover(&self.inner);
        let Some(state) = inner.windows.get_mut(label) else {
            return false;
        };
        if expected_incarnation.is_some_and(|expected| state.native_incarnation != expected) {
            return false;
        }
        state.dispatch_gen = state.dispatch_gen.saturating_add(1);
        true
    }

    /// Commit a `PageLoadEvent::Started` transition for `(label, incarnation)`.
    ///
    /// Advances `started_gen`, aligns `dispatch_gen`, resets `DocumentSupport`
    /// to `Unregistered`, wakes support waiters, and retires any pending
    /// preflight/finalize waiters bound to the outgoing document.
    pub(crate) fn on_page_load_started(&self, label: &str, incarnation: u64) -> Option<u64> {
        let (new_started_gen, notify) = {
            let mut inner = lock_or_recover(&self.inner);
            let new_gen = {
                let state = inner.windows.get_mut(label)?;
                if state.native_incarnation != incarnation {
                    return None;
                }
                let next = state.dispatch_gen.max(state.started_gen).saturating_add(1);
                state.started_gen = next;
                state.dispatch_gen = next;
                state.support = DocumentSupport::Unregistered;
                (next, Arc::clone(&state.support_notify))
            };
            inner.retire_waiters_for(label, Some(incarnation));
            new_gen
        };
        notify.notify_waiters();
        Some(new_started_gen)
    }

    /// Remove `label` when its window is destroyed. Ignores stale destroys from
    /// a replaced incarnation.
    pub(crate) fn on_window_destroyed(&self, label: &str, incarnation: Option<u64>) -> bool {
        let removed_notify = {
            let mut inner = lock_or_recover(&self.inner);
            if let Some(expected) = incarnation {
                if inner
                    .windows
                    .get(label)
                    .is_some_and(|state| state.native_incarnation != expected)
                {
                    return false;
                }
            }
            inner.retire_waiters_for(label, incarnation);
            inner.windows.remove(label).map(|s| s.support_notify)
        };
        if let Some(notify) = removed_notify {
            notify.notify_waiters();
        }
        true
    }

    /// Apply a `native_vocabulary` boot IPC observation to `label`'s current
    /// committed navigation.
    ///
    /// Transitions are strictly monotonic. `LegacyBootIpc` is permitted ONLY
    /// on remote windows (`is_remote == true`), never on local embedded
    /// windows. Contradictory evidence latches `ConflictUnverified`.
    pub(crate) fn record_native_vocabulary(
        &self,
        label: &str,
        is_remote: bool,
        preflight_protocol: Option<u32>,
    ) -> DocumentSupport {
        let (support, notify) = {
            let mut inner = lock_or_recover(&self.inner);
            let Some(state) = inner.windows.get_mut(label) else {
                return DocumentSupport::Unregistered;
            };
            let next = match (is_remote, preflight_protocol, &state.support) {
                (_, _, DocumentSupport::SettledInert) => return DocumentSupport::SettledInert,
                (true, None, DocumentSupport::Unregistered)
                | (true, None, DocumentSupport::LegacyBootIpc) => DocumentSupport::LegacyBootIpc,
                (false, None, DocumentSupport::Unregistered) => DocumentSupport::Unregistered,
                (_, None, DocumentSupport::ProtocolDeclared(_))
                | (_, None, DocumentSupport::Registered { .. })
                | (_, None, DocumentSupport::ConflictUnverified)
                | (false, None, DocumentSupport::LegacyBootIpc) => {
                    DocumentSupport::ConflictUnverified
                }
                (_, Some(ver), DocumentSupport::Unregistered) => {
                    DocumentSupport::ProtocolDeclared(ver)
                }
                (_, Some(ver), DocumentSupport::ProtocolDeclared(prev)) if *prev == ver => {
                    DocumentSupport::ProtocolDeclared(ver)
                }
                (
                    _,
                    Some(ver),
                    DocumentSupport::Registered {
                        document_id,
                        protocol_version,
                    },
                ) if *protocol_version == ver => DocumentSupport::Registered {
                    document_id: document_id.clone(),
                    protocol_version: *protocol_version,
                },
                (_, Some(_), _) => DocumentSupport::ConflictUnverified,
            };
            let changed = next != state.support;
            state.support = next.clone();
            (next, changed.then(|| Arc::clone(&state.support_notify)))
        };
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
        support
    }

    /// Handle `close_preflight_register` for `label`'s current committed
    /// navigation.
    pub(crate) fn register_page(
        &self,
        label: &str,
        document_id: String,
        protocol_version: u32,
    ) -> Result<PageBridgeRegistration, String> {
        if document_id.trim().is_empty() {
            return Err("close_preflight_register requires a non-empty document_id".to_string());
        }
        if protocol_version != CLOSE_PREFLIGHT_PROTOCOL_VERSION {
            let notify = {
                let mut inner = lock_or_recover(&self.inner);
                if let Some(state) = inner.windows.get_mut(label) {
                    if state.support != DocumentSupport::SettledInert {
                        state.support = DocumentSupport::ConflictUnverified;
                    }
                    Some(Arc::clone(&state.support_notify))
                } else {
                    None
                }
            };
            if let Some(notify) = notify {
                notify.notify_waiters();
            }
            return Err(format!(
                "unsupported close-preflight protocol version {protocol_version}"
            ));
        }

        let (result, notify) = {
            let mut inner = lock_or_recover(&self.inner);
            let Some(state) = inner.windows.get_mut(label) else {
                return Err(format!("window {label} has no active incarnation"));
            };
            match &state.support {
                DocumentSupport::SettledInert => {
                    return Err("the document has already departed".into())
                }
                DocumentSupport::Unregistered => {
                    state.support = DocumentSupport::Registered {
                        document_id,
                        protocol_version,
                    };
                    (Ok(()), Some(Arc::clone(&state.support_notify)))
                }
                DocumentSupport::ProtocolDeclared(ver) if *ver == protocol_version => {
                    state.support = DocumentSupport::Registered {
                        document_id,
                        protocol_version,
                    };
                    (Ok(()), Some(Arc::clone(&state.support_notify)))
                }
                DocumentSupport::Registered {
                    document_id: existing,
                    protocol_version: existing_ver,
                } if existing == &document_id && *existing_ver == protocol_version => {
                    (Ok(()), None)
                }
                DocumentSupport::LegacyBootIpc
                | DocumentSupport::ConflictUnverified
                | DocumentSupport::ProtocolDeclared(_)
                | DocumentSupport::Registered { .. } => {
                    state.support = DocumentSupport::ConflictUnverified;
                    (
                        Err(format!(
                            "conflicting close-preflight registration for window {label}"
                        )),
                        Some(Arc::clone(&state.support_notify)),
                    )
                }
            }
        };
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
        result.map(|()| PageBridgeRegistration {
            replacement_generation: 0,
            latest_ready_sequence: None,
        })
    }

    /// Synchronously classify `label`'s current bridge support without waiting.
    pub(crate) fn support_for_window(
        &self,
        label: &str,
        surface: WindowSurfaceClass,
    ) -> SupportClassification {
        if surface == WindowSurfaceClass::ExcludedStatic {
            return SupportClassification::UnsupportedOlder;
        }
        let Some(snapshot) = self.snapshot_window(label) else {
            return match surface {
                WindowSurfaceClass::ExcludedStatic | WindowSurfaceClass::ControlOrTerminalExec => {
                    SupportClassification::UnsupportedOlder
                }
                WindowSurfaceClass::LocalWorkspace | WindowSurfaceClass::RemoteWorkspace => {
                    SupportClassification::Unverified(UnverifiedReason::BootingOrHung)
                }
            };
        };
        classify_snapshot(surface, &snapshot)
    }

    /// Classify `label`, waiting up to `BOOT_EVIDENCE_WAIT` on an unregistered
    /// remote workspace page for boot IPC (`native_vocabulary` or
    /// `close_preflight_register`) to arrive.
    ///
    /// A `version_hint` older than `0.140` extends the wait from `600 ms` to
    /// `1200 ms`, never bypassing verification on timeout.
    pub(crate) async fn await_boot_evidence(
        &self,
        label: &str,
        surface: WindowSurfaceClass,
        version_hint: Option<&str>,
        deadline: Option<Instant>,
    ) -> SupportClassification {
        if surface != WindowSurfaceClass::RemoteWorkspace {
            return self.support_for_window(label, surface);
        }
        let base_wait = if is_older_than_0_140(version_hint) == Some(true) {
            BOOT_EVIDENCE_WAIT_LEGACY_HINT
        } else {
            BOOT_EVIDENCE_WAIT_DEFAULT
        };
        let wait_budget = clamp_timeout_to_deadline(base_wait, deadline, Instant::now());
        let tokio_deadline = tokio::time::Instant::now() + wait_budget;

        loop {
            let (snapshot, notify) = {
                let inner = lock_or_recover(&self.inner);
                let Some(state) = inner.windows.get(label) else {
                    return SupportClassification::Unverified(UnverifiedReason::BootingOrHung);
                };
                let snap = WindowDocSnapshot {
                    label: label.to_string(),
                    native_incarnation: state.native_incarnation,
                    dispatch_gen: state.dispatch_gen,
                    started_gen: state.started_gen,
                    support: state.support.clone(),
                };
                (snap, Arc::clone(&state.support_notify))
            };

            if snapshot.support != DocumentSupport::Unregistered {
                return classify_snapshot(surface, &snapshot);
            }

            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            // Re-check after arming the waiter so a state change between lock
            // release and `enable()` cannot miss a wakeup.
            if let Some(fresh) = self.snapshot_window(label) {
                if fresh.support != DocumentSupport::Unregistered {
                    return classify_snapshot(surface, &fresh);
                }
            } else {
                return SupportClassification::Unverified(UnverifiedReason::BootingOrHung);
            }

            if tokio::time::timeout_at(tokio_deadline, notified)
                .await
                .is_err()
            {
                return self.support_for_window(label, surface);
            }
        }
    }

    /// Register a pending report waiter BEFORE dispatching `chan:close-preflight`.
    pub(crate) fn begin_preflight_waiter(
        &self,
        label: &str,
        native_incarnation: u64,
        started_gen: u64,
        expected_document_id: Option<String>,
        mode: ClosePreflightMode,
    ) -> PreflightWaiterHandle {
        let request_id = Uuid::new_v4().to_string();
        let (ack_tx, ack_rx) = oneshot::channel();
        let (asking_tx, asking_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        {
            let mut inner = lock_or_recover(&self.inner);
            inner.pending_reports.insert(
                request_id.clone(),
                PendingReportEntry {
                    label: label.to_string(),
                    native_incarnation,
                    started_gen,
                    expected_document_id,
                    mode,
                    ack_tx: Some(ack_tx),
                    asking_tx: Some(asking_tx),
                    done_tx: Some(done_tx),
                },
            );
        }
        PreflightWaiterHandle {
            request_id,
            ack_rx,
            asking_rx,
            done_rx,
            inner: Arc::clone(&self.inner),
        }
    }

    /// Handle `close_preflight_ack` from `label`.
    pub(crate) fn handle_ack(
        &self,
        label: &str,
        request_id: &str,
        document_id: &str,
    ) -> Result<(), String> {
        if document_id.trim().is_empty() {
            return Err("close_preflight_ack requires a non-empty document_id".to_string());
        }
        let mut inner = lock_or_recover(&self.inner);
        let (win_inc, win_gen, registered_doc_id) = {
            let state = inner
                .windows
                .get(label)
                .ok_or_else(|| format!("window {label} is no longer tracked"))?;
            let reg_id = match &state.support {
                DocumentSupport::SettledInert => {
                    return Err(format!("window {label} document has already departed"));
                }
                DocumentSupport::Registered { document_id, .. } => Some(document_id.clone()),
                _ => None,
            };
            (state.native_incarnation, state.started_gen, reg_id)
        };
        if let Some(reg_id) = registered_doc_id.as_deref() {
            if reg_id != document_id {
                return Err(format!(
                    "close_preflight_ack document_id mismatch for window {label}"
                ));
            }
        }
        let entry = inner
            .pending_reports
            .get_mut(request_id)
            .ok_or_else(|| format!("no pending close-preflight request {request_id}"))?;
        if entry.label != label
            || entry.native_incarnation != win_inc
            || entry.started_gen != win_gen
        {
            return Err(format!(
                "stale close_preflight_ack for window {label} request {request_id}"
            ));
        }
        if let Some(expected) = entry.expected_document_id.as_deref() {
            if expected != document_id {
                return Err(format!(
                    "close_preflight_ack unexpected document_id for request {request_id}"
                ));
            }
        } else {
            entry.expected_document_id = Some(document_id.to_string());
        }
        if let Some(tx) = entry.ack_tx.take() {
            let _ = tx.send(Ok(document_id.to_string()));
        }
        Ok(())
    }

    /// Handle `close_preflight_report` from `label`.
    pub(crate) fn handle_report(
        &self,
        label: &str,
        report: ClosePreflightReport,
    ) -> Result<(), String> {
        let mut inner = lock_or_recover(&self.inner);
        let (win_inc, win_gen, registered_doc_id) = {
            let state = inner
                .windows
                .get(label)
                .ok_or_else(|| format!("window {label} is no longer tracked"))?;
            let reg_id = match &state.support {
                DocumentSupport::SettledInert => {
                    return Err(format!("window {label} document has already departed"));
                }
                DocumentSupport::Registered { document_id, .. } => Some(document_id.clone()),
                _ => None,
            };
            (state.native_incarnation, state.started_gen, reg_id)
        };
        if let Some(reg_id) = registered_doc_id.as_deref() {
            if reg_id != report.document_id {
                return Err(format!(
                    "close_preflight_report document_id mismatch for window {label}"
                ));
            }
        }
        let request_id = report.request_id.clone();
        let mode = {
            let entry = inner
                .pending_reports
                .get_mut(&request_id)
                .ok_or_else(|| format!("no pending close-preflight request {request_id}"))?;
            if entry.label != label
                || entry.native_incarnation != win_inc
                || entry.started_gen != win_gen
            {
                return Err(format!(
                    "stale close_preflight_report for window {label} request {request_id}"
                ));
            }
            if let Some(expected) = entry.expected_document_id.as_deref() {
                if expected != report.document_id {
                    return Err(format!(
                        "close_preflight_report document_id mismatch for request {request_id}"
                    ));
                }
            } else if report.document_id.trim().is_empty() {
                return Err("close_preflight_report requires a non-empty document_id".to_string());
            } else {
                entry.expected_document_id = Some(report.document_id.clone());
            }
            entry.mode
        };

        if let Err(reason) = report.validate(mode) {
            if let Some(mut failed) = inner.pending_reports.remove(&request_id) {
                if let Some(tx) = failed.done_tx.take() {
                    let _ = tx.send(Err(WaiterAbort::InvalidReport(reason.clone())));
                }
            }
            return Err(reason);
        }

        if report.is_asking() {
            if let Some(entry) = inner.pending_reports.get_mut(&request_id) {
                if let Some(tx) = entry.asking_tx.take() {
                    let _ = tx.send(report);
                }
            }
            return Ok(());
        }

        if let Some(mut completed) = inner.pending_reports.remove(&request_id) {
            if let Some(tx) = completed.done_tx.take() {
                let _ = tx.send(Ok(report));
            }
        }
        Ok(())
    }

    /// Register a pending finalize waiter BEFORE dispatching
    /// `chan:close-preflight-finalize`.
    pub(crate) fn begin_finalize_waiter(
        &self,
        label: &str,
        native_incarnation: u64,
        started_gen: u64,
        operation_id: String,
        document_id: String,
    ) -> FinalizeWaiterHandle {
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut inner = lock_or_recover(&self.inner);
            inner.pending_finalizes.insert(
                request_id.clone(),
                PendingFinalizeEntry {
                    label: label.to_string(),
                    native_incarnation,
                    started_gen,
                    operation_id,
                    document_id,
                    tx: Some(tx),
                },
            );
        }
        FinalizeWaiterHandle {
            request_id,
            rx,
            inner: Arc::clone(&self.inner),
        }
    }

    /// Handle `close_preflight_finalized` from `label`.
    pub(crate) fn handle_finalized(
        &self,
        label: &str,
        reply: ClosePreflightFinalized,
    ) -> Result<(), String> {
        let mut inner = lock_or_recover(&self.inner);
        let (win_inc, win_gen, registered_doc_id) = {
            let state = inner
                .windows
                .get(label)
                .ok_or_else(|| format!("window {label} is no longer tracked"))?;
            let reg_id = match &state.support {
                DocumentSupport::SettledInert => {
                    return Err(format!("window {label} document has already departed"));
                }
                DocumentSupport::Registered { document_id, .. } => Some(document_id.clone()),
                _ => None,
            };
            (state.native_incarnation, state.started_gen, reg_id)
        };
        if let Some(reg_id) = registered_doc_id.as_deref() {
            if reg_id != reply.document_id {
                return Err(format!(
                    "close_preflight_finalized document_id mismatch for window {label}"
                ));
            }
        }
        let request_id = reply.request_id.clone();
        let matches = inner.pending_finalizes.get(&request_id).is_some_and(|e| {
            e.label == label
                && e.native_incarnation == win_inc
                && e.started_gen == win_gen
                && e.operation_id == reply.operation_id
                && e.document_id == reply.document_id
        });
        if !matches {
            return Err(format!(
                "stale or unknown close_preflight_finalized for window {label} request {request_id}"
            ));
        }
        if let Some(mut entry) = inner.pending_finalizes.remove(&request_id) {
            if let Some(tx) = entry.tx.take() {
                let _ = tx.send(Ok(reply));
            }
        }
        Ok(())
    }
}

fn classify_snapshot(
    surface: WindowSurfaceClass,
    snapshot: &WindowDocSnapshot,
) -> SupportClassification {
    match surface {
        WindowSurfaceClass::ExcludedStatic => SupportClassification::UnsupportedOlder,
        WindowSurfaceClass::ControlOrTerminalExec => match &snapshot.support {
            DocumentSupport::Registered { document_id, .. } => SupportClassification::Current {
                native_incarnation: snapshot.native_incarnation,
                started_gen: snapshot.started_gen,
                document_id: Some(document_id.clone()),
            },
            DocumentSupport::ProtocolDeclared(_) => SupportClassification::Current {
                native_incarnation: snapshot.native_incarnation,
                started_gen: snapshot.started_gen,
                document_id: None,
            },
            DocumentSupport::SettledInert => {
                SupportClassification::Unverified(UnverifiedReason::SettledInert)
            }
            DocumentSupport::ConflictUnverified => {
                SupportClassification::Unverified(UnverifiedReason::ConflictingSupport)
            }
            DocumentSupport::Unregistered | DocumentSupport::LegacyBootIpc => {
                SupportClassification::UnsupportedOlder
            }
        },
        WindowSurfaceClass::LocalWorkspace => match &snapshot.support {
            DocumentSupport::Registered { document_id, .. } => SupportClassification::Current {
                native_incarnation: snapshot.native_incarnation,
                started_gen: snapshot.started_gen,
                document_id: Some(document_id.clone()),
            },
            DocumentSupport::ProtocolDeclared(_) => SupportClassification::Current {
                native_incarnation: snapshot.native_incarnation,
                started_gen: snapshot.started_gen,
                document_id: None,
            },
            DocumentSupport::SettledInert => {
                SupportClassification::Unverified(UnverifiedReason::SettledInert)
            }
            DocumentSupport::ConflictUnverified => {
                SupportClassification::Unverified(UnverifiedReason::ConflictingSupport)
            }
            DocumentSupport::Unregistered | DocumentSupport::LegacyBootIpc => {
                SupportClassification::Unverified(UnverifiedReason::BootingOrHung)
            }
        },
        WindowSurfaceClass::RemoteWorkspace => match &snapshot.support {
            DocumentSupport::Registered { document_id, .. } => SupportClassification::Current {
                native_incarnation: snapshot.native_incarnation,
                started_gen: snapshot.started_gen,
                document_id: Some(document_id.clone()),
            },
            DocumentSupport::ProtocolDeclared(_) => SupportClassification::Current {
                native_incarnation: snapshot.native_incarnation,
                started_gen: snapshot.started_gen,
                document_id: None,
            },
            DocumentSupport::LegacyBootIpc => SupportClassification::UnsupportedOlder,
            DocumentSupport::SettledInert => {
                SupportClassification::Unverified(UnverifiedReason::SettledInert)
            }
            DocumentSupport::ConflictUnverified => {
                SupportClassification::Unverified(UnverifiedReason::ConflictingSupport)
            }
            DocumentSupport::Unregistered => {
                SupportClassification::Unverified(UnverifiedReason::BootingOrHung)
            }
        },
    }
}

// ---------------------------------------------------------------------------
// CustomEvent JS builders & async window round-trip helpers
// ---------------------------------------------------------------------------

/// Build the JS statement dispatching `chan:close-preflight` on a window.
pub(crate) fn build_preflight_eval_js(
    detail: &ClosePreflightEventDetail,
) -> Result<String, String> {
    let payload = serde_json::to_string(detail)
        .map_err(|err| format!("serializing close-preflight detail: {err}"))?;
    Ok(format!(
        "window.dispatchEvent(new CustomEvent('chan:close-preflight', {{ detail: {payload} }}));"
    ))
}

/// Build the JS statement dispatching `chan:close-preflight-finalize` on a window.
pub(crate) fn build_finalize_eval_js(
    detail: &ClosePreflightFinalizeDetail,
) -> Result<String, String> {
    let payload = serde_json::to_string(detail)
        .map_err(|err| format!("serializing close-preflight-finalize detail: {err}"))?;
    Ok(format!(
        "window.dispatchEvent(new CustomEvent('chan:close-preflight-finalize', {{ detail: {payload} }}));"
    ))
}

/// Dispatch `chan:close-preflight` via `window.eval`.
pub(crate) fn dispatch_preflight_event<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    detail: &ClosePreflightEventDetail,
) -> Result<(), String> {
    let js = build_preflight_eval_js(detail)?;
    window
        .eval(&js)
        .map_err(|err| format!("dispatching close-preflight to {}: {err}", window.label()))
}

/// Dispatch `chan:close-preflight-finalize` via `window.eval`.
pub(crate) fn dispatch_finalize_event<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    detail: &ClosePreflightFinalizeDetail,
) -> Result<(), String> {
    let js = build_finalize_eval_js(detail)?;
    window.eval(&js).map_err(|err| {
        format!(
            "dispatching close-preflight-finalize to {}: {err}",
            window.label()
        )
    })
}

/// Target metadata for one window report round-trip.
#[derive(Debug, Clone)]
pub(crate) struct ReportTarget {
    pub native_incarnation: u64,
    pub started_gen: u64,
    pub expected_document_id: Option<String>,
}

/// Result of one window's report round-trip.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum WindowReportResult {
    Reported {
        document_id: String,
        report: ClosePreflightReport,
    },
    Unverified(UnverifiedReason),
}

/// Transport error during a finalize round-trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FinalizeTransportError {
    EvalError(String),
    Timeout,
    NavigationChanged,
}

fn map_done_channel(
    document_id: String,
    result: Result<Result<ClosePreflightReport, WaiterAbort>, oneshot::error::RecvError>,
) -> WindowReportResult {
    match result {
        Ok(Ok(report)) => WindowReportResult::Reported {
            document_id,
            report,
        },
        Ok(Err(WaiterAbort::NavigationChanged)) | Err(_) => {
            WindowReportResult::Unverified(UnverifiedReason::NavigationChanged)
        }
        Ok(Err(WaiterAbort::InvalidReport(reason))) => {
            WindowReportResult::Unverified(UnverifiedReason::InvalidReport(reason))
        }
    }
}

/// Execute one window's `chan:close-preflight` -> ACK -> (optional `asking`) ->
/// `done` round-trip.
///
/// In `Interactive` mode, receiving `phase == "asking"` stops `drain_deadline`
/// and invokes `on_asking` so the host can hide any covering launcher and raise
/// the window while awaiting the user's answer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_window_report(
    registry: &ClosePreflightRegistry,
    label: &str,
    target: &ReportTarget,
    action: ClosePreflightAction,
    mode: ClosePreflightMode,
    drain_ms: u64,
    active_transfer: ActiveTransferKind,
    ack_timeout: Duration,
    drain_deadline: Duration,
    dispatch: impl FnOnce(&ClosePreflightEventDetail) -> Result<(), String>,
    on_asking: impl FnOnce(ClosePreflightReport),
) -> WindowReportResult {
    let mut waiter = registry.begin_preflight_waiter(
        label,
        target.native_incarnation,
        target.started_gen,
        target.expected_document_id.clone(),
        mode,
    );
    let detail = ClosePreflightEventDetail {
        request_id: waiter.request_id.clone(),
        document_id: target.expected_document_id.clone(),
        action,
        mode,
        drain_ms,
        active_transfer,
    };
    if let Err(err) = dispatch(&detail) {
        return WindowReportResult::Unverified(UnverifiedReason::EvalError(err));
    }

    let document_id = match tokio::time::timeout(ack_timeout, &mut waiter.ack_rx).await {
        Ok(Ok(Ok(doc_id))) => doc_id,
        Ok(Ok(Err(WaiterAbort::NavigationChanged))) | Ok(Err(_)) => {
            return WindowReportResult::Unverified(UnverifiedReason::NavigationChanged);
        }
        Ok(Ok(Err(WaiterAbort::InvalidReport(reason)))) => {
            return WindowReportResult::Unverified(UnverifiedReason::InvalidReport(reason));
        }
        Err(_) => {
            return WindowReportResult::Unverified(UnverifiedReason::AckTimeout);
        }
    };

    if mode == ClosePreflightMode::Interactive {
        let sleep = tokio::time::sleep(drain_deadline);
        tokio::pin!(sleep);
        tokio::select! {
            done = &mut waiter.done_rx => map_done_channel(document_id, done),
            asking = &mut waiter.asking_rx => {
                if let Ok(asking_report) = asking {
                    on_asking(asking_report);
                    let done = (&mut waiter.done_rx).await;
                    map_done_channel(document_id, done)
                } else {
                    match tokio::time::timeout_at(sleep.deadline(), &mut waiter.done_rx).await {
                        Ok(done) => map_done_channel(document_id, done),
                        Err(_) => WindowReportResult::Unverified(UnverifiedReason::DrainTimeout),
                    }
                }
            }
            _ = &mut sleep => WindowReportResult::Unverified(UnverifiedReason::DrainTimeout),
        }
    } else {
        match tokio::time::timeout(drain_deadline, &mut waiter.done_rx).await {
            Ok(done) => map_done_channel(document_id, done),
            Err(_) => WindowReportResult::Unverified(UnverifiedReason::DrainTimeout),
        }
    }
}

/// Execute one window's `chan:close-preflight-finalize` -> reply round-trip.
pub(crate) async fn run_window_finalize(
    registry: &ClosePreflightRegistry,
    label: &str,
    native_incarnation: u64,
    started_gen: u64,
    mut detail: ClosePreflightFinalizeDetail,
    timeout: Duration,
    dispatch: impl FnOnce(&ClosePreflightFinalizeDetail) -> Result<(), String>,
) -> Result<ClosePreflightFinalized, FinalizeTransportError> {
    let mut waiter = registry.begin_finalize_waiter(
        label,
        native_incarnation,
        started_gen,
        detail.operation_id.clone(),
        detail.document_id.clone(),
    );
    detail.request_id = waiter.request_id.clone();
    if let Err(err) = dispatch(&detail) {
        return Err(FinalizeTransportError::EvalError(err));
    }
    await_finalize_reply(&mut waiter, timeout).await
}

/// Wait up to `timeout` for the reply to a finalize request dispatched under
/// `waiter`.
pub(crate) async fn await_finalize_reply(
    waiter: &mut FinalizeWaiterHandle,
    timeout: Duration,
) -> Result<ClosePreflightFinalized, FinalizeTransportError> {
    match tokio::time::timeout(timeout, &mut waiter.rx).await {
        Ok(Ok(Ok(reply))) => Ok(reply),
        Ok(Ok(Err(_))) | Ok(Err(_)) => Err(FinalizeTransportError::NavigationChanged),
        Err(_) => Err(FinalizeTransportError::Timeout),
    }
}

// ---------------------------------------------------------------------------
// Prepare classification, atomic commit gate, abort fan-out, and prompts
// ---------------------------------------------------------------------------

/// One participating registered window tracked across freeze, discard, commit
/// gate, and mandatory abort restore fan-out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedTarget {
    pub label: String,
    pub native_incarnation: u64,
    pub started_gen: u64,
    pub operation_id: String,
    pub document_id: String,
    pub intent: FinalizeIntent,
    pub short_lease_disarmed: bool,
    pub status: FinalizeStatus,
    pub verified_targets: Vec<VerifiedTarget>,
    /// True whenever the page may still be frozen or fenced and must receive
    /// `resume_and_restore` if the operation aborts.
    pub needs_abort_restore: bool,
}

/// Interpreted result of a single prepare (`freeze_and_verify`) or discard
/// (`commit_discard`) reply.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum PrepareStepOutcome {
    Frozen {
        short_lease_disarmed: bool,
        verified_targets: Vec<VerifiedTarget>,
        skip_discard_step: bool,
    },
    Discarded {
        short_lease_disarmed: bool,
        verified_targets: Vec<VerifiedTarget>,
    },
    NewlyProtected {
        updated_report: Option<ClosePreflightReport>,
        reasons: Vec<String>,
    },
    Stale {
        reasons: Vec<String>,
    },
    CopyUnavailable {
        reasons: Vec<String>,
    },
    RemoveFailed {
        in_doubt: bool,
        reasons: Vec<String>,
    },
    Error {
        not_frozen: bool,
        reasons: Vec<String>,
    },
}

/// Classify a `freeze_and_verify` reply.
///
/// For `Discard` intent, if `verified_targets` is empty and the page already
/// disarmed its short lease, `skip_discard_step` is `true` so the host skips a
/// redundant `commit_discard` round-trip.
pub(crate) fn classify_prepare_reply(
    intent: FinalizeIntent,
    disarm_short_lease: bool,
    reply: ClosePreflightFinalized,
) -> PrepareStepOutcome {
    match reply.status {
        FinalizeStatus::FrozenOk => {
            let skip_discard_step = match intent {
                FinalizeIntent::KeepOnDevice => disarm_short_lease,
                FinalizeIntent::Discard => {
                    reply.verified_targets.is_empty() && reply.short_lease_disarmed
                }
            };
            PrepareStepOutcome::Frozen {
                short_lease_disarmed: reply.short_lease_disarmed,
                verified_targets: reply.verified_targets,
                skip_discard_step,
            }
        }
        FinalizeStatus::NewlyProtected => PrepareStepOutcome::NewlyProtected {
            updated_report: reply.updated_report,
            reasons: reply.reasons,
        },
        FinalizeStatus::Stale => PrepareStepOutcome::Stale {
            reasons: reply.reasons,
        },
        FinalizeStatus::CopyUnavailable => PrepareStepOutcome::CopyUnavailable {
            reasons: reply.reasons,
        },
        FinalizeStatus::RemoveFailed => PrepareStepOutcome::RemoveFailed {
            in_doubt: reply.is_in_doubt_failure(),
            reasons: reply.reasons,
        },
        FinalizeStatus::Error => PrepareStepOutcome::Error {
            not_frozen: reply.is_not_frozen_error(),
            reasons: reply.reasons,
        },
        other => PrepareStepOutcome::Error {
            not_frozen: false,
            reasons: vec![format!("unexpected freeze_and_verify status: {other:?}")],
        },
    }
}

/// Classify a `commit_discard` reply.
///
/// Accepts `DiscardedOk` (including idempotent duplicate discard replies) and
/// flags `"not-frozen"` errors cleanly when an out-of-operation discard arrives.
pub(crate) fn classify_discard_reply(reply: ClosePreflightFinalized) -> PrepareStepOutcome {
    match reply.status {
        FinalizeStatus::DiscardedOk => PrepareStepOutcome::Discarded {
            short_lease_disarmed: reply.short_lease_disarmed,
            verified_targets: reply.verified_targets,
        },
        FinalizeStatus::Stale => PrepareStepOutcome::Stale {
            reasons: reply.reasons,
        },
        FinalizeStatus::RemoveFailed => PrepareStepOutcome::RemoveFailed {
            in_doubt: reply.is_in_doubt_failure(),
            reasons: reply.reasons,
        },
        FinalizeStatus::Error => PrepareStepOutcome::Error {
            not_frozen: reply.is_not_frozen_error(),
            reasons: reply.reasons,
        },
        FinalizeStatus::NewlyProtected => PrepareStepOutcome::NewlyProtected {
            updated_report: reply.updated_report,
            reasons: reply.reasons,
        },
        FinalizeStatus::CopyUnavailable => PrepareStepOutcome::CopyUnavailable {
            reasons: reply.reasons,
        },
        other => PrepareStepOutcome::Error {
            not_frozen: false,
            reasons: vec![format!("unexpected commit_discard status: {other:?}")],
        },
    }
}

/// Reason the atomic pre-commit gate refused teardown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommitGateRefusal {
    CallerRetired,
    CommitDeadlineExpired,
    ShortLeaseNotDisarmed { labels: Vec<String> },
    UnexpectedFinalizeStatus { labels: Vec<String> },
}

/// Verify all commit-gate preconditions before crossing the point of no return.
///
/// Requires an active caller, `now < effective_commit_deadline`, and every
/// prepared target reporting `FrozenOk | DiscardedOk` with
/// `short_lease_disarmed == true`.
pub(crate) fn verify_commit_gate(
    prepared: &[PreparedTarget],
    caller_retired: bool,
    cli_deadline: Option<Instant>,
    backstop_commit_deadline: Option<Instant>,
    now: Instant,
) -> Result<(), CommitGateRefusal> {
    if caller_retired {
        return Err(CommitGateRefusal::CallerRetired);
    }
    if let Some(deadline) = effective_commit_deadline(cli_deadline, backstop_commit_deadline) {
        if now >= deadline {
            return Err(CommitGateRefusal::CommitDeadlineExpired);
        }
    }

    let mut bad_status = Vec::new();
    let mut not_disarmed = Vec::new();
    for target in prepared {
        if !matches!(
            target.status,
            FinalizeStatus::FrozenOk | FinalizeStatus::DiscardedOk
        ) {
            bad_status.push(target.label.clone());
        } else if !target.short_lease_disarmed {
            not_disarmed.push(target.label.clone());
        }
    }
    if !bad_status.is_empty() {
        return Err(CommitGateRefusal::UnexpectedFinalizeStatus { labels: bad_status });
    }
    if !not_disarmed.is_empty() {
        return Err(CommitGateRefusal::ShortLeaseNotDisarmed {
            labels: not_disarmed,
        });
    }
    Ok(())
}

/// Build the mandatory `resume_and_restore` fan-out list for every prepared
/// target that may still be frozen or fenced when an operation aborts.
pub(crate) fn abort_restore_fanout(
    prepared: &[PreparedTarget],
) -> Vec<(String, ClosePreflightFinalizeDetail)> {
    prepared
        .iter()
        .filter(|target| target.needs_abort_restore)
        .map(|target| {
            (
                target.label.clone(),
                ClosePreflightFinalizeDetail::resume_and_restore(
                    target.operation_id.clone(),
                    Uuid::new_v4().to_string(),
                    target.document_id.clone(),
                ),
            )
        })
        .collect()
}

/// Dispatch `resume_and_restore` to every prepared window using `dispatch`.
pub(crate) fn dispatch_resume_and_restore_with(
    prepared: &[PreparedTarget],
    mut dispatch: impl FnMut(&str, &ClosePreflightFinalizeDetail) -> Result<(), String>,
) {
    for (label, detail) in abort_restore_fanout(prepared) {
        if let Err(err) = dispatch(&label, &detail) {
            tracing::warn!(%label, error = %err, "dispatching resume_and_restore failed");
        }
    }
}

/// Summary inputs for rendering a consolidated multi-window confirmation dialog.
///
/// Pre-protocol windows (`SupportClassification::UnsupportedOlder`) stay
/// silent: they are omitted from `unverified_window_titles` and `format_body()`,
/// and they do not disable Keep-on-device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MultiWindowPromptSummary {
    pub action_label: String,
    pub unconfirmed_window_titles: Vec<String>,
    pub unverified_window_titles: Vec<String>,
    pub copy_failure_reasons: Vec<String>,
    pub all_copies_stored: bool,
    pub active_transfer_window_titles: Vec<String>,
}

impl MultiWindowPromptSummary {
    /// Keep-on-device is offered ONLY when every participating window was
    /// verified and stored its recovery copies cleanly. Pre-protocol windows
    /// (`SupportClassification::UnsupportedOlder`) stay silent and do not
    /// disable Keep-on-device.
    pub(crate) fn can_keep_on_device(&self) -> bool {
        self.all_copies_stored && self.unverified_window_titles.is_empty()
    }

    /// Format the factual dialog body using unknown-existence wording whenever
    /// any window could not be verified.
    pub(crate) fn format_body(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.unconfirmed_window_titles.is_empty() {
            let names = self.unconfirmed_window_titles.join(", ");
            parts.push(format!(
                "Unconfirmed edits remain in {names} before you {}.",
                self.action_label
            ));
        }
        if !self.active_transfer_window_titles.is_empty() {
            let names = self.active_transfer_window_titles.join(", ");
            parts.push(format!(
                "Active file transfers in {names} will be cancelled."
            ));
        }
        if !self.all_copies_stored && !self.copy_failure_reasons.is_empty() {
            let reasons = self.copy_failure_reasons.join("; ");
            parts.push(format!(
                "Recovery copies could not be saved on this device ({reasons})."
            ));
        }
        if !self.unverified_window_titles.is_empty() {
            let joined = self.unverified_window_titles.join(", ");
            parts.push(format!(
                "{UNKNOWN_EXISTENCE_MULTI_PREFIX}{joined}{UNKNOWN_EXISTENCE_MULTI_SUFFIX}"
            ));
        }
        if parts.is_empty() {
            format!("Confirm before you {}.", self.action_label)
        } else {
            parts.join("\n\n")
        }
    }
}

/// Format the unknown-existence fallback prompt for a single unverified window.
/// When a local active file transfer is in progress, the single fallback prompt
/// names both the transfer that will be cancelled and the unverified edits.
pub(crate) fn format_single_window_unverified_prompt(
    window_title: &str,
    reason: &str,
    active_transfer: ActiveTransferKind,
) -> String {
    let edits = format!(
        "Cannot verify whether {window_title} has unsaved edits ({reason}). If this window saved a device copy, it could not be removed automatically."
    );
    match active_transfer {
        ActiveTransferKind::Local => format!(
            "\"{window_title}\" has an active file transfer in progress that will be cancelled if you continue.\n\n{edits}"
        ),
        ActiveTransferKind::None | ActiveTransferKind::Remote => edits,
    }
}

/// Present the native multi-window unconfirmed-edits dialog.
pub(crate) fn prompt_multi_window_unconfirmed(
    parent: Option<&tauri::WebviewWindow>,
    title: &str,
    summary: &MultiWindowPromptSummary,
    confirm_label: &str,
) -> crate::native_dialog::UnconfirmedCloseChoice {
    let body = summary.format_body();
    crate::native_dialog::quit_unconfirmed_edits(
        parent,
        title,
        &body,
        summary.can_keep_on_device(),
        confirm_label,
    )
}

/// Present the native 2-button fallback dialog for a single unverified window
/// (never offering keep-on-device).
pub(crate) fn prompt_single_window_unverified(
    parent: Option<&tauri::WebviewWindow>,
    title: &str,
    window_title: &str,
    reason: &str,
    active_transfer: ActiveTransferKind,
    confirm_label: &str,
) -> crate::native_dialog::UnconfirmedCloseChoice {
    let body = format_single_window_unverified_prompt(window_title, reason, active_transfer);
    crate::native_dialog::quit_unconfirmed_edits(parent, title, &body, false, confirm_label)
}

/// Expected native window presence and identity captured at admission before
/// preflight so commit turns reject newly opened or replaced windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpectedNativeTarget {
    Absent,
    Present {
        native_incarnation: u64,
        started_gen: u64,
    },
}

/// Mismatch detected when re-verifying expected native target identity on the
/// UI thread immediately before mutating a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetChange {
    NewlyPresent,
    IdentityChanged,
}

// ---------------------------------------------------------------------------
// Exclusive window claims
// ---------------------------------------------------------------------------

/// Kind of in-flight close/hide/quit/disconnect/reload operation owning a
/// window claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimKind {
    SingleClose,
    SingleHide,
    Quit,
    Disconnect,
    TmuxDetach,
    Reload,
}

impl ClaimKind {
    /// Whether this claim belongs to whole-app shutdown rather than a scoped
    /// window or connection gesture.
    pub(crate) fn is_quit(self) -> bool {
        matches!(self, Self::Quit)
    }
}

/// Lifecycle state of an active window claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimInvalidation {
    Active,
    Destroyed,
    Navigated,
}

/// Exclusive ownership token held on one window during close preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowClaim {
    pub op_id: Uuid,
    pub kind: ClaimKind,
    pub native_incarnation: u64,
    pub document_id: Option<String>,
    pub started_gen: u64,
    pub invalidation: ClaimInvalidation,
}

#[derive(Default)]
struct WindowClaimsInner {
    map: HashMap<String, WindowClaim>,
    deferred_last_window_exit: bool,
}

/// Leaf-locked table of active exclusive window claims.
///
/// Lock order: whenever both `ShutdownCoordinator` and `WindowClaims` are
/// locked, callers MUST lock `shutdown` before `window_claims`.
#[derive(Default)]
pub(crate) struct WindowClaims {
    inner: Mutex<WindowClaimsInner>,
    on_non_quit_drained: OnceLock<Arc<dyn Fn() + Send + Sync>>,
}

/// RAII guard that releases every claim it acquired on drop if still owned by
/// its `op_id`.
pub(crate) struct WindowClaimGuard {
    claims: Arc<WindowClaims>,
    op_id: Uuid,
    labels: Vec<String>,
    active: bool,
}

impl WindowClaimGuard {
    /// Operation id owning this batch of claims.
    pub(crate) fn op_id(&self) -> Uuid {
        self.op_id
    }

    fn release_inner(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let fire_deferred = {
            let mut inner = lock_or_recover(&self.claims.inner);
            for label in &self.labels {
                if inner.map.get(label).is_some_and(|c| c.op_id == self.op_id) {
                    inner.map.remove(label);
                }
            }
            if inner.deferred_last_window_exit
                && !inner.map.values().any(|claim| !claim.kind.is_quit())
            {
                inner.deferred_last_window_exit = false;
                true
            } else {
                false
            }
        };
        if fire_deferred {
            if let Some(callback) = self.claims.on_non_quit_drained.get() {
                callback();
            }
        }
    }
}

impl Drop for WindowClaimGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

impl WindowClaims {
    /// Register the callback invoked outside the claims lock once the last
    /// non-quit claim drains after a deferred last-window exit request.
    pub(crate) fn set_on_non_quit_drained<F>(&self, callback: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        let _ = self.on_non_quit_drained.set(Arc::new(callback));
    }

    /// Whether any active non-quit claim is currently held.
    pub(crate) fn has_non_quit_claim(&self) -> bool {
        let inner = lock_or_recover(&self.inner);
        inner.map.values().any(|claim| !claim.kind.is_quit())
    }

    /// Deterministic first claimed label belonging to a non-quit operation.
    pub(crate) fn first_non_quit_claim_label(&self) -> Option<String> {
        let inner = lock_or_recover(&self.inner);
        inner
            .map
            .iter()
            .filter(|(_, claim)| !claim.kind.is_quit())
            .map(|(label, _)| label.clone())
            .min()
    }

    /// Whether `label` is currently held by `op_id` and was cleanly destroyed
    /// without navigating first.
    pub(crate) fn is_destroyed_for_op(&self, op_id: Uuid, label: &str) -> bool {
        let inner = lock_or_recover(&self.inner);
        inner.map.get(label).is_some_and(|claim| {
            claim.op_id == op_id && claim.invalidation == ClaimInvalidation::Destroyed
        })
    }

    /// Acquire an exclusive claim on one window label.
    pub(crate) fn claim_single(
        self: &Arc<Self>,
        label: String,
        claim: WindowClaim,
    ) -> Result<WindowClaimGuard, String> {
        let op_id = claim.op_id;
        self.claim_batch(vec![(label, claim)]).map_err(|conflicts| {
            let first = conflicts.first().map(String::as_str).unwrap_or("window");
            format!("window {first} already has a close or hide in progress (op {op_id})")
        })
    }

    /// Atomically acquire exclusive claims on all `(label, claim)` pairs or
    /// fail without mutating the map, returning the conflicting labels.
    pub(crate) fn claim_batch(
        self: &Arc<Self>,
        entries: Vec<(String, WindowClaim)>,
    ) -> Result<WindowClaimGuard, Vec<String>> {
        let op_id = entries
            .first()
            .map(|(_, claim)| claim.op_id)
            .unwrap_or_else(Uuid::new_v4);
        let labels = self.try_claim_batch_raw(entries)?;
        Ok(WindowClaimGuard {
            claims: Arc::clone(self),
            op_id,
            labels,
            active: true,
        })
    }

    /// Low-level atomic batch acquisition without an RAII guard.
    pub(crate) fn try_claim_batch_raw(
        &self,
        entries: Vec<(String, WindowClaim)>,
    ) -> Result<Vec<String>, Vec<String>> {
        let mut inner = lock_or_recover(&self.inner);
        let mut conflicts = Vec::new();
        let mut seen = HashSet::new();
        for (label, _) in &entries {
            if inner.map.contains_key(label) || !seen.insert(label.clone()) {
                conflicts.push(label.clone());
            }
        }
        if !conflicts.is_empty() {
            conflicts.sort();
            conflicts.dedup();
            return Err(conflicts);
        }
        let mut labels = Vec::with_capacity(entries.len());
        for (label, claim) in entries {
            labels.push(label.clone());
            inner.map.insert(label, claim);
        }
        Ok(labels)
    }

    /// Mark an active claim invalidated when `label` begins loading a new
    /// document generation on `incarnation`.
    pub(crate) fn invalidate_for_navigation(
        &self,
        label: &str,
        incarnation: u64,
        new_started_gen: u64,
    ) -> bool {
        let mut inner = lock_or_recover(&self.inner);
        if let Some(claim) = inner.map.get_mut(label) {
            if claim.native_incarnation == incarnation && claim.started_gen != new_started_gen {
                claim.invalidation = ClaimInvalidation::Navigated;
                return true;
            }
        }
        false
    }

    /// Mark an active claim invalidated when `label` is destroyed. Only
    /// transitions `Active -> Destroyed` so a prior navigation invalidation is
    /// never masked by a subsequent destroy.
    pub(crate) fn invalidate_for_destroy(&self, label: &str, incarnation: Option<u64>) -> bool {
        let mut inner = lock_or_recover(&self.inner);
        if let Some(claim) = inner.map.get_mut(label) {
            if incarnation.is_none_or(|inc| claim.native_incarnation == inc)
                && claim.invalidation == ClaimInvalidation::Active
            {
                claim.invalidation = ClaimInvalidation::Destroyed;
                return true;
            }
        }
        false
    }

    /// Verify every `(label, native_incarnation, started_gen)` in `expected` is
    /// still actively claimed by `op_id` and uninvalidated.
    pub(crate) fn verify_claims(
        &self,
        op_id: Uuid,
        expected: &[(String, u64, u64)],
    ) -> Result<(), String> {
        let inner = lock_or_recover(&self.inner);
        for (label, inc, started_gen) in expected {
            let Some(claim) = inner.map.get(label) else {
                return Err(format!("claim missing for window {label}"));
            };
            if claim.op_id != op_id {
                return Err(format!("claim for window {label} belongs to another op"));
            }
            if claim.invalidation != ClaimInvalidation::Active {
                return Err(format!("claim for window {label} was invalidated"));
            }
            if claim.native_incarnation != *inc || claim.started_gen != *started_gen {
                return Err(format!(
                    "window {label} identity changed during close preflight"
                ));
            }
        }
        Ok(())
    }

    /// Verify quit claims while permitting shrink-only inventory changes.
    ///
    /// Every label still in `live_eligible_labels` must remain `Active` with
    /// matching `(op_id, native_incarnation, started_gen)` (rejecting
    /// navigation or same-label replacement). Labels absent from
    /// `live_eligible_labels` are permitted iff owned by `op_id` and cleanly
    /// destroyed (or no longer live without a navigation invalidation).
    pub(crate) fn verify_quit_claims_shrink_only(
        &self,
        op_id: Uuid,
        expected_claimed: &[(String, u64, u64)],
        live_eligible_labels: &[String],
    ) -> Result<(), String> {
        let live_set: HashSet<&str> = live_eligible_labels.iter().map(String::as_str).collect();
        let inner = lock_or_recover(&self.inner);
        for (label, inc, started_gen) in expected_claimed {
            let Some(claim) = inner.map.get(label) else {
                return Err(format!("claim missing for window {label}"));
            };
            if claim.op_id != op_id {
                return Err(format!("claim for window {label} belongs to another op"));
            }
            if claim.native_incarnation != *inc || claim.started_gen != *started_gen {
                return Err(format!(
                    "window {label} identity changed during close preflight"
                ));
            }
            if live_set.contains(label.as_str()) {
                if claim.invalidation != ClaimInvalidation::Active {
                    return Err(format!("claim for window {label} was invalidated"));
                }
            } else if claim.invalidation == ClaimInvalidation::Navigated {
                return Err(format!(
                    "claim for window {label} was invalidated by navigation"
                ));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Connection admission sealing and generation epoch fencing
// ---------------------------------------------------------------------------

/// Epoch and token fence captured when a devserver connect attempt starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectFence {
    pub epoch: u64,
    pub gateway_epoch: Option<u64>,
    pub token: u64,
}

/// How a devserver connect request fared at admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectAdmission {
    /// Admitted: the attempt owns the devserver's connecting slot under this fence.
    Admitted(ConnectFence),
    /// Another connect for the devserver is in flight; this request joins it.
    InFlight,
    /// The devserver is already connected, so there is nothing to do.
    Connected,
}

/// Classification of a devserver connect attempt's fence under `ConnectionAdmission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectFenceStatus {
    /// Unsealed, entity epochs match, and the active connecting token matches.
    Current,
    /// Entity epochs and active connecting token still match, but an entity
    /// seal is temporarily held (for example, an in-flight disconnect that has
    /// not committed yet).
    TemporarilySealed,
    /// An entity epoch advanced or the active connecting token no longer
    /// matches (invalidated by disconnect or replaced by a newer connect).
    Stale,
}

#[derive(Default)]
struct ConnectionAdmissionInner {
    sealed_devservers: HashMap<String, usize>,
    sealed_gateways: HashMap<String, usize>,
    devserver_epochs: HashMap<String, u64>,
    gateway_epochs: HashMap<String, u64>,
    connecting_tokens: HashMap<String, u64>,
    next_token: u64,
}

impl ConnectionAdmissionInner {
    fn is_sealed(&self, devserver_id: Option<&str>, gateway_id: Option<&str>) -> bool {
        let ds_sealed =
            devserver_id.is_some_and(|id| self.sealed_devservers.get(id).copied().unwrap_or(0) > 0);
        let gw_sealed =
            gateway_id.is_some_and(|id| self.sealed_gateways.get(id).copied().unwrap_or(0) > 0);
        ds_sealed || gw_sealed
    }

    fn devserver_epoch(&self, devserver_id: &str) -> u64 {
        self.devserver_epochs
            .get(devserver_id)
            .copied()
            .unwrap_or(0)
    }

    fn gateway_epoch(&self, gateway_id: &str) -> u64 {
        self.gateway_epochs.get(gateway_id).copied().unwrap_or(0)
    }

    fn fence_status(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        fence: ConnectFence,
    ) -> ConnectFenceStatus {
        if self.devserver_epoch(devserver_id) != fence.epoch {
            return ConnectFenceStatus::Stale;
        }
        if self.connecting_tokens.get(devserver_id).copied() != Some(fence.token) {
            return ConnectFenceStatus::Stale;
        }
        if let Some(gw_id) = gateway_id {
            if fence.gateway_epoch != Some(self.gateway_epoch(gw_id)) {
                return ConnectFenceStatus::Stale;
            }
        }
        if self.is_sealed(Some(devserver_id), gateway_id) {
            return ConnectFenceStatus::TemporarilySealed;
        }
        ConnectFenceStatus::Current
    }

    fn fence_matches(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        fence: ConnectFence,
    ) -> bool {
        self.fence_status(devserver_id, gateway_id, fence) == ConnectFenceStatus::Current
    }
}

/// Per-devserver and per-gateway admission seals and invalidation epochs.
///
/// Prevents a stale connect attempt paused during network I/O from publishing
/// connections, adopting retired WireGuard tunnels, or spawning watcher tasks
/// after a concurrent disconnect or forget committed.
#[derive(Default)]
pub(crate) struct ConnectionAdmission {
    inner: Mutex<ConnectionAdmissionInner>,
}

/// RAII seal guard that unseals its entities on drop and runs an optional
/// wake callback when an operation aborts instead of committing.
pub(crate) struct ConnectionSealGuard {
    admission: Arc<ConnectionAdmission>,
    devserver_ids: Vec<String>,
    gateway_ids: Vec<String>,
    on_unseal: Option<Box<dyn FnOnce() + Send>>,
    active: bool,
}

impl ConnectionSealGuard {
    /// Attach a callback executed after unsealing (for example, waking live
    /// watcher views after an aborted disconnect).
    pub(crate) fn with_on_unseal(mut self, callback: impl FnOnce() + Send + 'static) -> Self {
        self.on_unseal = Some(Box::new(callback));
        self
    }

    /// Suppress the abort wake callback once teardown has committed.
    pub(crate) fn suppress_unseal_callback(&mut self) {
        self.on_unseal = None;
    }

    fn unseal_inner(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.admission
            .unseal_entities(&self.devserver_ids, &self.gateway_ids);
        if let Some(callback) = self.on_unseal.take() {
            callback();
        }
    }
}

impl Drop for ConnectionSealGuard {
    fn drop(&mut self) {
        self.unseal_inner();
    }
}

impl ConnectionAdmission {
    /// Whether either `devserver_id` or `gateway_id` is currently sealed.
    pub(crate) fn is_entity_sealed(
        &self,
        devserver_id: Option<&str>,
        gateway_id: Option<&str>,
    ) -> bool {
        let inner = lock_or_recover(&self.inner);
        inner.is_sealed(devserver_id, gateway_id)
    }

    /// Reference-counted seal for `devserver_ids` and `gateway_ids`, released
    /// automatically when the returned guard drops.
    pub(crate) fn seal_entities(
        self: &Arc<Self>,
        devserver_ids: Vec<String>,
        gateway_ids: Vec<String>,
    ) -> ConnectionSealGuard {
        {
            let mut inner = lock_or_recover(&self.inner);
            for id in &devserver_ids {
                *inner.sealed_devservers.entry(id.clone()).or_insert(0) += 1;
            }
            for id in &gateway_ids {
                *inner.sealed_gateways.entry(id.clone()).or_insert(0) += 1;
            }
        }
        ConnectionSealGuard {
            admission: Arc::clone(self),
            devserver_ids,
            gateway_ids,
            on_unseal: None,
            active: true,
        }
    }

    /// Decrement seal counts for `devserver_ids` and `gateway_ids`.
    pub(crate) fn unseal_entities(&self, devserver_ids: &[String], gateway_ids: &[String]) {
        let mut inner = lock_or_recover(&self.inner);
        for id in devserver_ids {
            if let Some(count) = inner.sealed_devservers.get_mut(id) {
                if *count <= 1 {
                    inner.sealed_devservers.remove(id);
                } else {
                    *count -= 1;
                }
            }
        }
        for id in gateway_ids {
            if let Some(count) = inner.sealed_gateways.get_mut(id) {
                if *count <= 1 {
                    inner.sealed_gateways.remove(id);
                } else {
                    *count -= 1;
                }
            }
        }
    }

    /// Start a devserver connect attempt, rejecting if the devserver or its
    /// owning gateway is sealed and returning the epoch/token fence.
    #[cfg(test)]
    pub(crate) fn begin_devserver_connect(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
    ) -> Result<ConnectFence, String> {
        let mut inner = lock_or_recover(&self.inner);
        if inner.is_sealed(Some(devserver_id), gateway_id) {
            return Err(format!(
                "devserver {devserver_id} is closing or disconnecting"
            ));
        }
        let epoch = inner.devserver_epoch(devserver_id);
        let gateway_epoch = gateway_id.map(|gw| inner.gateway_epoch(gw));
        inner.next_token = inner.next_token.saturating_add(1);
        let token = inner.next_token;
        inner
            .connecting_tokens
            .insert(devserver_id.to_string(), token);
        Ok(ConnectFence {
            epoch,
            gateway_epoch,
            token,
        })
    }

    /// [`Self::admit_devserver_connect`] with no connection state to recheck.
    #[cfg(test)]
    pub(crate) fn begin_devserver_connect_atomic(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        connecting_set: &Mutex<HashSet<String>>,
    ) -> Result<Option<ConnectFence>, String> {
        match self
            .admit_devserver_connect(devserver_id, gateway_id, connecting_set, || Ok(false))?
        {
            ConnectAdmission::Admitted(fence) => Ok(Some(fence)),
            ConnectAdmission::InFlight | ConnectAdmission::Connected => Ok(None),
        }
    }

    /// Atomically admit a devserver connect attempt and mark `devserver_id` in
    /// `connecting_set` under strict `connection_admission -> devserver_connecting`
    /// lock order.
    ///
    /// `connected` runs under the admission lock before any slot is taken and
    /// answers whether the devserver is connected already (`Ok(true)`) or why a
    /// connect is refused (`Err`). Connection publication and teardown change
    /// that state under the same lock, so a request that read it earlier cannot
    /// be admitted over a connection published since. It runs before the seal
    /// check: a Connect of a devserver connected already changes nothing, so it
    /// answers `Connected` while a teardown holds the seal too.
    pub(crate) fn admit_devserver_connect(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        connecting_set: &Mutex<HashSet<String>>,
        connected: impl FnOnce() -> Result<bool, String>,
    ) -> Result<ConnectAdmission, String> {
        let mut inner = lock_or_recover(&self.inner);
        if connected()? {
            return Ok(ConnectAdmission::Connected);
        }
        if inner.is_sealed(Some(devserver_id), gateway_id) {
            return Err(format!(
                "devserver {devserver_id} is closing or disconnecting"
            ));
        }
        let mut connecting = lock_or_recover(connecting_set);
        if !connecting.insert(devserver_id.to_string()) {
            return Ok(ConnectAdmission::InFlight);
        }
        let epoch = inner.devserver_epoch(devserver_id);
        let gateway_epoch = gateway_id.map(|gw| inner.gateway_epoch(gw));
        inner.next_token = inner.next_token.saturating_add(1);
        let token = inner.next_token;
        inner
            .connecting_tokens
            .insert(devserver_id.to_string(), token);
        Ok(ConnectAdmission::Admitted(ConnectFence {
            epoch,
            gateway_epoch,
            token,
        }))
    }

    /// Start a gateway connect attempt, rejecting if sealed and returning the
    /// current gateway epoch.
    pub(crate) fn begin_gateway_connect(&self, gateway_id: &str) -> Result<u64, String> {
        let inner = lock_or_recover(&self.inner);
        if inner.is_sealed(None, Some(gateway_id)) {
            return Err(format!("gateway {gateway_id} is closing or disconnecting"));
        }
        Ok(inner.gateway_epoch(gateway_id))
    }

    /// Check whether `devserver_id` is still at `expected_epoch`.
    #[cfg(test)]
    pub(crate) fn is_devserver_epoch_current(
        &self,
        devserver_id: &str,
        expected_epoch: u64,
    ) -> bool {
        let inner = lock_or_recover(&self.inner);
        inner.devserver_epoch(devserver_id) == expected_epoch
    }

    /// Check whether a devserver connect fence is still unsealed and current.
    pub(crate) fn is_devserver_fence_current(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        fence: ConnectFence,
    ) -> bool {
        let inner = lock_or_recover(&self.inner);
        inner.fence_matches(devserver_id, gateway_id, fence)
    }

    /// Run `f` while holding the admission lock iff `fence` is still unsealed
    /// and current. Keeps connection publication and watcher wiring atomic
    /// against concurrent teardown invalidation.
    pub(crate) fn with_devserver_fence_locked<R>(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        fence: ConnectFence,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let inner = lock_or_recover(&self.inner);
        if !inner.fence_matches(devserver_id, gateway_id, fence) {
            return None;
        }
        Some(f())
    }

    /// Inspect `fence`'s exact status (`Current`, `TemporarilySealed`, or
    /// `Stale`) and run `f` inside the same `connection_admission` critical
    /// section.
    pub(crate) fn with_devserver_fence_status_locked<R>(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        fence: ConnectFence,
        f: impl FnOnce(ConnectFenceStatus) -> R,
    ) -> R {
        let inner = lock_or_recover(&self.inner);
        let status = inner.fence_status(devserver_id, gateway_id, fence);
        f(status)
    }

    /// Atomically verify `fence` is still unsealed and current, bump
    /// `devserver_id`'s epoch, clear its active connecting token, and execute
    /// `f` inside the same critical section. Returns `None` without mutating
    /// anything if `fence` is sealed or stale.
    pub(crate) fn invalidate_devserver_if_fence_current<R>(
        &self,
        devserver_id: &str,
        gateway_id: Option<&str>,
        fence: ConnectFence,
        f: impl FnOnce(u64) -> R,
    ) -> Option<R> {
        let mut inner = lock_or_recover(&self.inner);
        if !inner.fence_matches(devserver_id, gateway_id, fence) {
            return None;
        }
        let entry = inner
            .devserver_epochs
            .entry(devserver_id.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        let next = *entry;
        inner.connecting_tokens.remove(devserver_id);
        Some(f(next))
    }

    /// Check whether a gateway epoch is still unsealed and current.
    pub(crate) fn is_gateway_epoch_current(&self, gateway_id: &str, expected_epoch: u64) -> bool {
        let inner = lock_or_recover(&self.inner);
        !inner.is_sealed(None, Some(gateway_id))
            && inner.gateway_epoch(gateway_id) == expected_epoch
    }

    /// Run `f` while holding the admission lock iff `gateway_id` is unsealed
    /// and still at `expected_epoch`.
    #[cfg(test)]
    pub(crate) fn with_gateway_epoch_locked<R>(
        &self,
        gateway_id: &str,
        expected_epoch: u64,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let inner = lock_or_recover(&self.inner);
        if inner.is_sealed(None, Some(gateway_id))
            || inner.gateway_epoch(gateway_id) != expected_epoch
        {
            return None;
        }
        Some(f())
    }

    /// Invalidate a devserver by bumping its epoch and clearing its active
    /// connecting token.
    #[cfg(test)]
    pub(crate) fn invalidate_devserver(&self, devserver_id: &str) -> u64 {
        self.invalidate_devserver_with(devserver_id, |epoch| epoch)
    }

    /// Bump `devserver_id`'s epoch, clear its connecting token, and execute `f`
    /// inside the same critical section so connection removal stays atomic.
    pub(crate) fn invalidate_devserver_with<R>(
        &self,
        devserver_id: &str,
        f: impl FnOnce(u64) -> R,
    ) -> R {
        let mut inner = lock_or_recover(&self.inner);
        let entry = inner
            .devserver_epochs
            .entry(devserver_id.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        let next = *entry;
        inner.connecting_tokens.remove(devserver_id);
        f(next)
    }

    /// [`Self::invalidate_devserver_with`] only while `owns` still holds under
    /// the admission lock, so a retirement that started for one connection
    /// generation cannot invalidate a replacement published since. Returns
    /// `None` without bumping the epoch when it does not.
    pub(crate) fn invalidate_devserver_if<R>(
        &self,
        devserver_id: &str,
        owns: impl FnOnce() -> bool,
        f: impl FnOnce(u64) -> R,
    ) -> Option<R> {
        let mut inner = lock_or_recover(&self.inner);
        if !owns() {
            return None;
        }
        let entry = inner
            .devserver_epochs
            .entry(devserver_id.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        let next = *entry;
        inner.connecting_tokens.remove(devserver_id);
        Some(f(next))
    }

    /// Run `f` under the admission lock, ordered against every connection
    /// publication and invalidation.
    pub(crate) fn with_admission_locked<R>(&self, f: impl FnOnce() -> R) -> R {
        let _inner = lock_or_recover(&self.inner);
        f()
    }

    /// Whether the admission lock is held right now, by any thread.
    #[cfg(test)]
    pub(crate) fn is_admission_locked(&self) -> bool {
        matches!(
            self.inner.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// Invalidate `gateway_id` and every synthesized devserver row belonging
    /// to it.
    #[cfg(test)]
    pub(crate) fn invalidate_gateway(
        &self,
        gateway_id: &str,
        synth_devserver_ids: &[String],
    ) -> u64 {
        self.invalidate_gateway_with(gateway_id, synth_devserver_ids, |epoch| epoch)
    }

    /// Bump `gateway_id` and its synthesized devserver epochs and execute `f`
    /// inside the same critical section.
    pub(crate) fn invalidate_gateway_with<R>(
        &self,
        gateway_id: &str,
        synth_devserver_ids: &[String],
        f: impl FnOnce(u64) -> R,
    ) -> R {
        let mut inner = lock_or_recover(&self.inner);
        let gw_entry = inner
            .gateway_epochs
            .entry(gateway_id.to_string())
            .or_insert(0);
        *gw_entry = gw_entry.saturating_add(1);
        let next_gw = *gw_entry;

        let short_id = gateway_id.strip_prefix("gw-").unwrap_or(gateway_id);
        let real_prefix = format!("gw:{short_id}:");
        let legacy_prefix = format!("gw::{gateway_id}::");
        let mut targets: HashSet<String> = synth_devserver_ids.iter().cloned().collect();
        for key in inner.devserver_epochs.keys() {
            if key.starts_with(&real_prefix) || key.starts_with(&legacy_prefix) {
                targets.insert(key.clone());
            }
        }
        for key in inner.connecting_tokens.keys() {
            if key.starts_with(&real_prefix) || key.starts_with(&legacy_prefix) {
                targets.insert(key.clone());
            }
        }
        for synth in targets {
            let entry = inner.devserver_epochs.entry(synth.clone()).or_insert(0);
            *entry = entry.saturating_add(1);
            inner.connecting_tokens.remove(&synth);
        }
        f(next_gw)
    }

    /// Clear `devserver_id`'s connecting token ONLY if it still equals `token`,
    /// preventing a failed older connect from clearing a newer attempt's flag.
    #[cfg(test)]
    pub(crate) fn clear_connecting_if_token(&self, devserver_id: &str, token: u64) -> bool {
        let mut inner = lock_or_recover(&self.inner);
        if inner.connecting_tokens.get(devserver_id).copied() == Some(token) {
            inner.connecting_tokens.remove(devserver_id);
            true
        } else {
            false
        }
    }

    /// Atomically clear `devserver_id`'s connecting token and remove it from
    /// `connecting_set` iff the active token still matches `token`, under strict
    /// `connection_admission -> devserver_connecting` lock order.
    pub(crate) fn clear_connecting_atomic(
        &self,
        devserver_id: &str,
        token: u64,
        connecting_set: &Mutex<HashSet<String>>,
    ) -> bool {
        let mut inner = lock_or_recover(&self.inner);
        if inner.connecting_tokens.get(devserver_id).copied() == Some(token) {
            inner.connecting_tokens.remove(devserver_id);
            lock_or_recover(connecting_set).remove(devserver_id);
            true
        } else {
            false
        }
    }

    /// Report whether `token` is still the active connecting token for
    /// `devserver_id`.
    #[cfg(test)]
    pub(crate) fn is_connecting_token_current(&self, devserver_id: &str, token: u64) -> bool {
        let inner = lock_or_recover(&self.inner);
        inner.connecting_tokens.get(devserver_id).copied() == Some(token)
    }
}

// ---------------------------------------------------------------------------
// ShutdownCoordinator, UpgradeState, and macOS applicationShouldTerminate:
// ---------------------------------------------------------------------------

/// Coalesced desktop updater lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
pub(crate) enum UpgradeState {
    #[default]
    Idle,
    Checking,
    Downloading,
    #[cfg_attr(windows, allow(dead_code))]
    Installing,
    PendingRestart {
        version: String,
    },
}

/// Platform-neutral target action owned by `ShutdownCoordinator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownTargetAction {
    Exit(i32),
    #[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
    Restart,
    #[cfg_attr(not(windows), allow(dead_code))]
    InstallUpdate,
    MacOsTerminateReply,
}

/// State for an in-flight whole-app quit or update-restart preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveQuitPreflight {
    pub op_id: Uuid,
    pub requested_action: ShutdownTargetAction,
    pub macos_terminate_owned: bool,
    pub macos_terminate_replies_pending: usize,
    pub focus_label: Option<String>,
}

/// Serialized lifecycle phase for whole-app shutdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShutdownPhase {
    Running {
        active_quit: Option<ActiveQuitPreflight>,
    },
    Draining {
        action: ShutdownTargetAction,
        keep_promised: bool,
        macos_terminate_replies_pending: usize,
    },
    Exiting {
        action: ShutdownTargetAction,
    },
}

impl Default for ShutdownPhase {
    fn default() -> Self {
        Self::Running { active_quit: None }
    }
}

/// Reason a whole-app quit preflight could not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QuitStartBlocked {
    AlreadyExiting,
    AlreadyDraining,
    ActiveQuit { focus_label: Option<String> },
    NonQuitClaim { holder_label: Option<String> },
}

/// Result of atomically committing `Running -> Draining`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommittedQuitDraining {
    pub final_action: ShutdownTargetAction,
    pub keep_promised: bool,
    pub macos_terminate_owned: bool,
}

/// Reason the atomic `Running -> Draining` commit gate refused shutdown.
///
/// On every refusal variant, `ShutdownCoordinator` stays in `Running` so the
/// application can never wedge in `Draining`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QuitCommitRefusal {
    NotActiveQuit,
    GateRefused(CommitGateRefusal),
    ClaimInvalidated(String),
    NewEligibleWindow { label: String },
}

/// Serialized coordinator governing whole-app quit, update restart, and macOS
/// `applicationShouldTerminate:` single-reply ownership.
#[derive(Debug, Default)]
pub(crate) struct ShutdownCoordinator {
    phase: ShutdownPhase,
}

impl ShutdownCoordinator {
    /// Current shutdown phase.
    #[cfg(test)]
    pub(crate) fn phase(&self) -> &ShutdownPhase {
        &self.phase
    }

    /// Whether shutdown has entered `Draining`.
    pub(crate) fn is_draining(&self) -> bool {
        matches!(self.phase, ShutdownPhase::Draining { .. })
    }

    /// Whether shutdown is draining or exiting.
    pub(crate) fn is_draining_or_exiting(&self) -> bool {
        matches!(
            self.phase,
            ShutdownPhase::Draining { .. } | ShutdownPhase::Exiting { .. }
        )
    }

    /// Whether a non-quit operation may acquire `WindowClaims`.
    pub(crate) fn can_claim_non_quit(&self) -> bool {
        matches!(self.phase, ShutdownPhase::Running { active_quit: None })
    }

    /// Whether `RunEvent::ExitRequested` should pass without `prevent_exit()`.
    ///
    /// During `Draining` this always returns `false` so implicit window
    /// destruction never bypasses teardown. In `Exiting`, `MacOsTerminateReply`
    /// returns `false` because AppKit's `replyToApplicationShouldTerminate:`
    /// drives final exit.
    pub(crate) fn allows_tauri_exit_requested(&self) -> bool {
        match self.phase {
            ShutdownPhase::Running { .. } | ShutdownPhase::Draining { .. } => false,
            ShutdownPhase::Exiting { action } => {
                !matches!(action, ShutdownTargetAction::MacOsTerminateReply)
            }
        }
    }

    /// Begin a whole-app quit or update-restart preflight under strict
    /// `shutdown -> window_claims` lock order.
    pub(crate) fn try_begin_quit_preflight(
        &mut self,
        claims: &WindowClaims,
        op_id: Uuid,
        requested_action: ShutdownTargetAction,
    ) -> Result<(), QuitStartBlocked> {
        match &self.phase {
            ShutdownPhase::Exiting { .. } => Err(QuitStartBlocked::AlreadyExiting),
            ShutdownPhase::Draining { .. } => Err(QuitStartBlocked::AlreadyDraining),
            ShutdownPhase::Running {
                active_quit: Some(active),
            } => Err(QuitStartBlocked::ActiveQuit {
                focus_label: active.focus_label.clone(),
            }),
            ShutdownPhase::Running { active_quit: None } => {
                if claims.has_non_quit_claim() {
                    return Err(QuitStartBlocked::NonQuitClaim {
                        holder_label: claims.first_non_quit_claim_label(),
                    });
                }
                self.phase = ShutdownPhase::Running {
                    active_quit: Some(ActiveQuitPreflight {
                        op_id,
                        requested_action,
                        macos_terminate_owned: false,
                        macos_terminate_replies_pending: 0,
                        focus_label: None,
                    }),
                };
                Ok(())
            }
        }
    }

    /// Transition an idle `Running` coordinator directly into `Draining` when
    /// zero workspace windows require preflight.
    pub(crate) fn try_begin_direct_draining(
        &mut self,
        claims: &WindowClaims,
        action: ShutdownTargetAction,
        keep_promised: bool,
    ) -> Result<ShutdownTargetAction, QuitStartBlocked> {
        self.try_begin_direct_draining_inner(claims, action, keep_promised, false)
    }

    /// Transition an idle `Running` coordinator directly into `Draining` on a
    /// last-window exit, atomically arming `deferred_last_window_exit` under
    /// `shutdown -> window_claims` when a non-quit claim is still draining so
    /// releasing the last non-quit claim retries exit without a lost wakeup.
    pub(crate) fn try_begin_last_window_direct_draining(
        &mut self,
        claims: &WindowClaims,
        action: ShutdownTargetAction,
        keep_promised: bool,
    ) -> Result<ShutdownTargetAction, QuitStartBlocked> {
        self.try_begin_direct_draining_inner(claims, action, keep_promised, true)
    }

    fn try_begin_direct_draining_inner(
        &mut self,
        claims: &WindowClaims,
        action: ShutdownTargetAction,
        keep_promised: bool,
        defer_if_non_quit_blocked: bool,
    ) -> Result<ShutdownTargetAction, QuitStartBlocked> {
        match &self.phase {
            ShutdownPhase::Exiting { .. } => Err(QuitStartBlocked::AlreadyExiting),
            ShutdownPhase::Draining { .. } => Err(QuitStartBlocked::AlreadyDraining),
            ShutdownPhase::Running {
                active_quit: Some(active),
            } => Err(QuitStartBlocked::ActiveQuit {
                focus_label: active.focus_label.clone(),
            }),
            ShutdownPhase::Running { active_quit: None } => {
                let mut inner = lock_or_recover(&claims.inner);
                if inner.map.values().any(|claim| !claim.kind.is_quit()) {
                    if defer_if_non_quit_blocked {
                        inner.deferred_last_window_exit = true;
                    }
                    let holder_label = inner
                        .map
                        .iter()
                        .filter(|(_, claim)| !claim.kind.is_quit())
                        .map(|(label, _)| label.clone())
                        .min();
                    return Err(QuitStartBlocked::NonQuitClaim { holder_label });
                }
                inner.deferred_last_window_exit = false;
                drop(inner);
                self.phase = ShutdownPhase::Draining {
                    action,
                    keep_promised,
                    macos_terminate_replies_pending: 0,
                };
                Ok(action)
            }
        }
    }

    /// Atomically commit a single-window claimed shutdown (such as
    /// `terminal-exec`) directly from `Running { active_quit: None }` into
    /// `Draining` under strict `shutdown -> window_claims` lock order without
    /// releasing the window claim before `Draining` takes effect.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_commit_claimed_direct_draining(
        &mut self,
        claims: &WindowClaims,
        op_id: Uuid,
        expected_claimed: &[(String, u64, u64)],
        prepared: &[PreparedTarget],
        backstop_deadline: Option<Instant>,
        now: Instant,
        action: ShutdownTargetAction,
        keep_promised: bool,
    ) -> Result<ShutdownTargetAction, String> {
        if !matches!(self.phase, ShutdownPhase::Running { active_quit: None }) {
            return Err("shutdown or quit already in progress".to_string());
        }
        verify_commit_gate(prepared, false, None, backstop_deadline, now)
            .map_err(|err| format!("commit gate refused direct shutdown: {err:?}"))?;

        let mut inner = lock_or_recover(&claims.inner);
        for (label, inc, started_gen) in expected_claimed {
            let Some(claim) = inner.map.get(label) else {
                return Err(format!("claim missing for window {label}"));
            };
            if claim.op_id != op_id {
                return Err(format!("claim for window {label} belongs to another op"));
            }
            if claim.invalidation != ClaimInvalidation::Active {
                return Err(format!("claim for window {label} was invalidated"));
            }
            if claim.native_incarnation != *inc || claim.started_gen != *started_gen {
                return Err(format!(
                    "window {label} identity changed during close preflight"
                ));
            }
        }
        if inner
            .map
            .values()
            .any(|claim| !claim.kind.is_quit() && claim.op_id != op_id)
        {
            return Err("another close or hide is in progress".to_string());
        }
        inner.deferred_last_window_exit = false;
        drop(inner);

        self.phase = ShutdownPhase::Draining {
            action,
            keep_promised,
            macos_terminate_replies_pending: 0,
        };
        Ok(action)
    }

    /// Record the window label currently hosting or parenting the active quit
    /// prompt so a coalesced Dock Quit can bring it forward.
    pub(crate) fn set_active_quit_focus_label(&mut self, op_id: Uuid, label: Option<String>) {
        if let ShutdownPhase::Running {
            active_quit: Some(active),
        } = &mut self.phase
        {
            if active.op_id == op_id {
                active.focus_label = label;
            }
        }
    }

    /// Cancel an active quit preflight, returning how many macOS
    /// `NSTerminateLater` requests were coalesced so the caller can discharge
    /// exact-once `replyToApplicationShouldTerminate(false)` outside the lock.
    pub(crate) fn cancel_active_quit(&mut self, op_id: Uuid) -> usize {
        if let ShutdownPhase::Running { active_quit } = &mut self.phase {
            if active_quit
                .as_ref()
                .is_some_and(|active| active.op_id == op_id)
            {
                if let Some(active) = active_quit.take() {
                    return active.macos_terminate_replies_pending;
                }
            }
        }
        0
    }

    /// Atomically verify claims, inventory, short-lease disarm proof, and
    /// `effective_commit_deadline`, transitioning `Running -> Draining` ONLY
    /// when every gate succeeds.
    ///
    /// Shrink-only inventory changes (a claimed window closed cleanly before
    /// commit) are permitted; any newly appeared eligible window refuses so the
    /// caller can re-run preflight while staying in `Running`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_commit_quit_draining(
        &mut self,
        claims: &WindowClaims,
        op_id: Uuid,
        expected_claimed: &[(String, u64, u64)],
        live_eligible_labels: &[String],
        prepared: &[PreparedTarget],
        keep_promised: bool,
        cli_deadline: Option<Instant>,
        backstop_commit_deadline: Option<Instant>,
        now: Instant,
    ) -> Result<CommittedQuitDraining, QuitCommitRefusal> {
        let active = match &self.phase {
            ShutdownPhase::Running {
                active_quit: Some(active),
            } if active.op_id == op_id => active.clone(),
            _ => return Err(QuitCommitRefusal::NotActiveQuit),
        };

        let live_set: HashSet<&str> = live_eligible_labels.iter().map(String::as_str).collect();
        let surviving_prepared: Vec<PreparedTarget> = prepared
            .iter()
            .filter(|target| live_set.contains(target.label.as_str()))
            .cloned()
            .collect();

        verify_commit_gate(
            &surviving_prepared,
            false,
            cli_deadline,
            backstop_commit_deadline,
            now,
        )
        .map_err(QuitCommitRefusal::GateRefused)?;

        claims
            .verify_quit_claims_shrink_only(op_id, expected_claimed, live_eligible_labels)
            .map_err(QuitCommitRefusal::ClaimInvalidated)?;

        let claimed_set: HashSet<&str> = expected_claimed
            .iter()
            .map(|(label, _, _)| label.as_str())
            .collect();
        for live in live_eligible_labels {
            if !claimed_set.contains(live.as_str()) {
                return Err(QuitCommitRefusal::NewEligibleWindow {
                    label: live.clone(),
                });
            }
        }

        let macos_terminate_owned =
            active.macos_terminate_owned || active.macos_terminate_replies_pending > 0;
        let final_action = if macos_terminate_owned {
            ShutdownTargetAction::MacOsTerminateReply
        } else {
            active.requested_action
        };
        self.phase = ShutdownPhase::Draining {
            action: final_action,
            keep_promised,
            macos_terminate_replies_pending: active.macos_terminate_replies_pending,
        };
        Ok(CommittedQuitDraining {
            final_action,
            keep_promised,
            macos_terminate_owned,
        })
    }

    /// Transition `Draining -> Exiting`, returning the final action and the
    /// count of pending macOS terminate replies to discharge exact-once with
    /// `true` outside the lock.
    pub(crate) fn finish_draining_to_exiting(&mut self) -> Option<(ShutdownTargetAction, usize)> {
        match self.phase {
            ShutdownPhase::Draining {
                action,
                macos_terminate_replies_pending,
                ..
            } => {
                let final_action = if macos_terminate_replies_pending > 0 {
                    ShutdownTargetAction::MacOsTerminateReply
                } else {
                    action
                };
                self.phase = ShutdownPhase::Exiting {
                    action: final_action,
                };
                Some((final_action, macos_terminate_replies_pending))
            }
            ShutdownPhase::Running { .. } | ShutdownPhase::Exiting { .. } => None,
        }
    }

    /// Exit `Draining` back to `Running` when Windows `InstallUpdate` aborts
    /// due to an unverified storage flush, returning any pending macOS reply
    /// count to discharge with `false`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn abort_draining_to_running(&mut self) -> usize {
        match self.phase {
            ShutdownPhase::Draining {
                macos_terminate_replies_pending,
                ..
            } => {
                self.phase = ShutdownPhase::Running { active_quit: None };
                macos_terminate_replies_pending
            }
            ShutdownPhase::Running { .. } | ShutdownPhase::Exiting { .. } => 0,
        }
    }
}

/// Pure decision produced by `decide_macos_should_terminate`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum MacTerminateDecision {
    /// Return `NSTerminateNow` (`1`) synchronously.
    TerminateNow,
    /// Return `NSTerminateCancel` (`0`) synchronously; raise `raise_label` and
    /// surface a busy notice AFTER releasing locks.
    TerminateCancel {
        raise_label: Option<String>,
        notify_busy: bool,
    },
    /// Return `NSTerminateLater` (`2`) synchronously; spawn quit preflight when
    /// `start_quit == true`, or focus the active quit prompt when coalescing.
    TerminateLater {
        start_quit: bool,
        op_id: Option<Uuid>,
        focus_label: Option<String>,
    },
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl MacTerminateDecision {
    /// Numeric `NSApplicationTerminateReply` value:
    /// `0` = `NSTerminateCancel`, `1` = `NSTerminateNow`, `2` = `NSTerminateLater`.
    pub(crate) fn reply_code(&self) -> usize {
        match self {
            Self::TerminateCancel { .. } => 0,
            Self::TerminateNow => 1,
            Self::TerminateLater { .. } => 2,
        }
    }
}

/// Pure 6-arm decision function for macOS `applicationShouldTerminate:`.
///
/// Caller holds `&mut ShutdownCoordinator` and passes `&WindowClaims`, keeping
/// the strict `shutdown -> window_claims` lock order and releasing both locks
/// before executing any UI focus, notice emission, or task spawn.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn decide_macos_should_terminate(
    coordinator: &mut ShutdownCoordinator,
    claims: &WindowClaims,
    new_op_id: Uuid,
) -> MacTerminateDecision {
    match &mut coordinator.phase {
        ShutdownPhase::Exiting {
            action:
                ShutdownTargetAction::Exit(_)
                | ShutdownTargetAction::MacOsTerminateReply
                | ShutdownTargetAction::InstallUpdate,
        } => MacTerminateDecision::TerminateNow,
        ShutdownPhase::Exiting {
            action: ShutdownTargetAction::Restart,
        } => MacTerminateDecision::TerminateCancel {
            raise_label: None,
            notify_busy: false,
        },
        ShutdownPhase::Draining {
            action,
            macos_terminate_replies_pending,
            ..
        } => {
            *macos_terminate_replies_pending = macos_terminate_replies_pending.saturating_add(1);
            *action = ShutdownTargetAction::MacOsTerminateReply;
            MacTerminateDecision::TerminateLater {
                start_quit: false,
                op_id: None,
                focus_label: None,
            }
        }
        ShutdownPhase::Running {
            active_quit: Some(active),
        } => {
            active.macos_terminate_replies_pending =
                active.macos_terminate_replies_pending.saturating_add(1);
            active.macos_terminate_owned = true;
            MacTerminateDecision::TerminateLater {
                start_quit: false,
                op_id: Some(active.op_id),
                focus_label: active.focus_label.clone(),
            }
        }
        ShutdownPhase::Running { active_quit: None } => {
            if claims.has_non_quit_claim() {
                return MacTerminateDecision::TerminateCancel {
                    raise_label: claims.first_non_quit_claim_label(),
                    notify_busy: true,
                };
            }
            coordinator.phase = ShutdownPhase::Running {
                active_quit: Some(ActiveQuitPreflight {
                    op_id: new_op_id,
                    requested_action: ShutdownTargetAction::MacOsTerminateReply,
                    macos_terminate_owned: true,
                    macos_terminate_replies_pending: 1,
                    focus_label: None,
                }),
            };
            MacTerminateDecision::TerminateLater {
                start_quit: true,
                op_id: Some(new_op_id),
                focus_label: None,
            }
        }
    }
}

/// Lock `shutdown` -> `window_claims`, run `decide_macos_should_terminate`,
/// release BOTH locks, and then invoke the matching callback outside all locks.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn dispatch_macos_should_terminate<FStart, FFocus, FCancel>(
    shutdown: &Mutex<ShutdownCoordinator>,
    claims: &WindowClaims,
    new_op_id: Uuid,
    on_start_quit: FStart,
    on_focus_active: FFocus,
    on_cancel_busy: FCancel,
) -> usize
where
    FStart: FnOnce(Uuid),
    FFocus: FnOnce(Option<String>),
    FCancel: FnOnce(Option<String>),
{
    let decision = {
        let mut guard = lock_or_recover(shutdown);
        decide_macos_should_terminate(&mut guard, claims, new_op_id)
    };
    let code = decision.reply_code();
    match decision {
        MacTerminateDecision::TerminateNow => {}
        MacTerminateDecision::TerminateCancel {
            raise_label,
            notify_busy,
        } => {
            if (notify_busy || raise_label.is_some())
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    on_cancel_busy(raise_label);
                }))
                .is_err()
            {
                tracing::error!("panic caught inside macOS terminate busy callback");
            }
        }
        MacTerminateDecision::TerminateLater {
            start_quit,
            op_id,
            focus_label,
        } => {
            if start_quit {
                if let Some(op_id) = op_id {
                    struct StartQuitRollback<'a> {
                        shutdown: &'a Mutex<ShutdownCoordinator>,
                        op_id: Uuid,
                        armed: bool,
                    }
                    impl Drop for StartQuitRollback<'_> {
                        fn drop(&mut self) {
                            if self.armed {
                                let mut guard = lock_or_recover(self.shutdown);
                                let _ = guard.cancel_active_quit(self.op_id);
                            }
                        }
                    }
                    let mut rollback = StartQuitRollback {
                        shutdown,
                        op_id,
                        armed: true,
                    };
                    let started =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                            on_start_quit(op_id);
                        }));
                    if started.is_ok() {
                        rollback.armed = false;
                        return code;
                    }
                    drop(rollback);
                    tracing::error!(
                        "panic caught starting macOS quit preflight; cancelling termination"
                    );
                    return 0;
                }
            } else if op_id.is_some()
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    on_focus_active(focus_label);
                }))
                .is_err()
            {
                tracing::error!("panic caught inside macOS terminate focus callback");
            }
        }
    }
    code
}

/// RAII guard guaranteeing that an active quit preflight discharges any
/// coalesced macOS `NSTerminateLater` cycle with `false` exact-once if the
/// preflight cancels, errors, or unwinds before entering `Draining`.
pub(crate) struct MacTerminateClaim {
    shutdown: Arc<Mutex<ShutdownCoordinator>>,
    op_id: Uuid,
    armed: bool,
    on_reply: Arc<dyn Fn(bool) + Send + Sync>,
}

impl MacTerminateClaim {
    /// Create a claim wired to a custom reply hook (used on non-macOS builds
    /// and in unit tests).
    pub(crate) fn with_reply_hook<F>(
        shutdown: Arc<Mutex<ShutdownCoordinator>>,
        op_id: Uuid,
        on_reply: F,
    ) -> Self
    where
        F: Fn(bool) + Send + Sync + 'static,
    {
        Self {
            shutdown,
            op_id,
            armed: true,
            on_reply: Arc::new(on_reply),
        }
    }

    /// Create a claim wired to `macos_terminate::reply_to_application_should_terminate`.
    #[cfg(target_os = "macos")]
    pub(crate) fn new_macos(shutdown: Arc<Mutex<ShutdownCoordinator>>, op_id: Uuid) -> Self {
        Self::with_reply_hook(
            shutdown,
            op_id,
            crate::macos_terminate::reply_to_application_should_terminate,
        )
    }

    /// Disarm this guard once `Running -> Draining` has transferred reply
    /// ownership into `Draining`.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Explicitly cancel the active quit preflight and discharge `false` once
    /// if macOS was waiting on `NSTerminateLater`.
    pub(crate) fn cancel_now(mut self) {
        self.discharge_cancel();
    }

    fn discharge_cancel(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let pending = {
            let mut guard = lock_or_recover(&self.shutdown);
            guard.cancel_active_quit(self.op_id)
        };
        if pending > 0 {
            (self.on_reply)(false);
        }
    }
}

impl Drop for MacTerminateClaim {
    fn drop(&mut self) {
        self.discharge_cancel();
    }
}

/// Transition `Draining -> Exiting` and invoke `on_reply(true)` exact-once
/// outside the lock whenever AppKit is awaiting a terminate reply.
pub(crate) fn discharge_draining_to_exiting(
    shutdown: &Mutex<ShutdownCoordinator>,
    on_reply: impl FnOnce(bool),
) -> Option<ShutdownTargetAction> {
    let outcome = {
        let mut guard = lock_or_recover(shutdown);
        guard.finish_draining_to_exiting()
    };
    let (action, replies) = outcome?;
    if replies > 0 || action == ShutdownTargetAction::MacOsTerminateReply {
        on_reply(true);
    }
    Some(action)
}

#[cfg(target_os = "macos")]
type MacTerminateHandler = dyn Fn(&tauri::AppHandle) -> usize + Send + Sync;

#[cfg(target_os = "macos")]
static MACOS_TERMINATE_HANDLER: OnceLock<Arc<MacTerminateHandler>> = OnceLock::new();

/// Register the desktop callback invoked by `macos_terminate.rs` when AppKit
/// sends `applicationShouldTerminate:`.
#[cfg(target_os = "macos")]
pub(crate) fn set_macos_terminate_handler<F>(handler: F)
where
    F: Fn(&tauri::AppHandle) -> usize + Send + Sync + 'static,
{
    let _ = MACOS_TERMINATE_HANDLER.set(Arc::new(handler));
}

/// Entry point called by `macos_terminate::application_should_terminate`.
/// Returns `0` (`Cancel`), `1` (`Now`), or `2` (`Later`).
#[cfg(target_os = "macos")]
pub(crate) fn handle_macos_should_terminate(app: &tauri::AppHandle) -> usize {
    match MACOS_TERMINATE_HANDLER.get() {
        Some(handler) => handler(app),
        None => {
            tracing::warn!(
                "applicationShouldTerminate: arrived before a terminate handler was registered"
            );
            1
        }
    }
}

// ---------------------------------------------------------------------------
// DestroyBarrier and multi-barrier hub
// ---------------------------------------------------------------------------

/// Barrier awaiting `WindowEvent::Destroyed` across a set of window labels,
/// optionally pinned to each label's `(native_incarnation, started_gen)` at
/// registration time so an overdue fallback never destroys a replacement.
pub(crate) struct DestroyBarrier {
    remaining: Mutex<HashMap<String, Option<(u64, u64)>>>,
    notify: Notify,
}

impl DestroyBarrier {
    /// Construct a barrier tracking `labels`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(labels: impl IntoIterator<Item = String>) -> Self {
        Self::new_with_identities(labels.into_iter().map(|label| (label, None)))
    }

    /// Construct a barrier tracking `(label, expected_identity)` pairs.
    pub(crate) fn new_with_identities(
        entries: impl IntoIterator<Item = (String, Option<(u64, u64)>)>,
    ) -> Self {
        Self {
            remaining: Mutex::new(entries.into_iter().collect()),
            notify: Notify::new(),
        }
    }

    /// Record that `label` finished destroying.
    pub(crate) fn mark_destroyed(&self, label: &str) {
        let empty = {
            let mut remaining = lock_or_recover(&self.remaining);
            if remaining.remove(label).is_none() {
                return;
            }
            remaining.is_empty()
        };
        if empty {
            self.notify.notify_waiters();
        }
    }

    /// Whether `label` is still pending destruction in this barrier and, if an
    /// expected `(native_incarnation, started_gen)` identity was recorded at
    /// registration time, still matches `current_identity`.
    pub(crate) fn is_pending_matching(
        &self,
        label: &str,
        current_identity: Option<(u64, u64)>,
    ) -> bool {
        let remaining = lock_or_recover(&self.remaining);
        let Some(expected) = remaining.get(label) else {
            return false;
        };
        match expected {
            Some(exp) => current_identity == Some(*exp),
            None => true,
        }
    }

    /// Snapshot sorted labels that have not yet been destroyed.
    pub(crate) fn remaining_labels(&self) -> Vec<String> {
        let remaining = lock_or_recover(&self.remaining);
        let mut labels: Vec<String> = remaining.keys().cloned().collect();
        labels.sort();
        labels
    }

    /// Wait up to `timeout` for all tracked labels to be destroyed, returning
    /// any remaining undestroyed labels (empty on full success).
    pub(crate) async fn wait_all(&self, timeout: Duration) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let pending = self.remaining_labels();
            if pending.is_empty() {
                return Vec::new();
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.remaining_labels();
            }
        }
    }
}

/// Broadcast hub routing `WindowEvent::Destroyed` notifications to every
/// currently active `DestroyBarrier` without interference between concurrent
/// operations.
#[derive(Default)]
pub(crate) struct DestroyBarrierHub {
    next_id: AtomicU64,
    barriers: Arc<Mutex<HashMap<u64, Arc<DestroyBarrier>>>>,
}

/// RAII registration removing its `DestroyBarrier` from the hub on drop.
pub(crate) struct DestroyBarrierRegistration {
    id: u64,
    barrier: Arc<DestroyBarrier>,
    barriers: Arc<Mutex<HashMap<u64, Arc<DestroyBarrier>>>>,
}

impl DestroyBarrierRegistration {
    /// Access the underlying `DestroyBarrier`.
    pub(crate) fn barrier(&self) -> &DestroyBarrier {
        &self.barrier
    }

    /// Clone a handle to the underlying `DestroyBarrier` for main-thread checks.
    pub(crate) fn barrier_arc(&self) -> Arc<DestroyBarrier> {
        Arc::clone(&self.barrier)
    }

    /// Wait up to `timeout` for all labels registered on this barrier.
    pub(crate) async fn wait_all(&self, timeout: Duration) -> Vec<String> {
        self.barrier.wait_all(timeout).await
    }
}

impl Drop for DestroyBarrierRegistration {
    fn drop(&mut self) {
        let mut map = lock_or_recover(&self.barriers);
        map.remove(&self.id);
    }
}

impl DestroyBarrierHub {
    /// Register a new `DestroyBarrier` for `labels`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn register(
        &self,
        labels: impl IntoIterator<Item = String>,
    ) -> DestroyBarrierRegistration {
        self.register_with_identities(labels.into_iter().map(|label| (label, None)))
    }

    /// Register a new `DestroyBarrier` pinned to each label's expected identity.
    pub(crate) fn register_with_identities(
        &self,
        entries: impl IntoIterator<Item = (String, Option<(u64, u64)>)>,
    ) -> DestroyBarrierRegistration {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let barrier = Arc::new(DestroyBarrier::new_with_identities(entries));
        {
            let mut map = lock_or_recover(&self.barriers);
            map.insert(id, Arc::clone(&barrier));
        }
        DestroyBarrierRegistration {
            id,
            barrier,
            barriers: Arc::clone(&self.barriers),
        }
    }

    /// Broadcast destruction of `label` to all active barriers.
    pub(crate) fn mark_destroyed(&self, label: &str) {
        let snapshot: Vec<Arc<DestroyBarrier>> = {
            let map = lock_or_recover(&self.barriers);
            map.values().cloned().collect()
        };
        for barrier in snapshot {
            barrier.mark_destroyed(label);
        }
    }
}

// ---------------------------------------------------------------------------
// Two-UDF Windows WebView2 flush verification state machine
// ---------------------------------------------------------------------------

/// Independent WebView2 User Data Folders owned by the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum WebView2Udf {
    Workspace,
    Launcher,
}

/// Observed exit outcome of one tracked WebView2 browser process generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebView2ExitOutcome {
    Running,
    Normal,
    Failed,
}

#[cfg_attr(not(windows), allow(dead_code))]
const EXIT_OUTCOME_RUNNING: u8 = 0;
const EXIT_OUTCOME_NORMAL: u8 = 1;
const EXIT_OUTCOME_FAILED: u8 = 2;

impl WebView2ExitOutcome {
    fn from_raw(raw: u8) -> Self {
        match raw {
            EXIT_OUTCOME_NORMAL => Self::Normal,
            EXIT_OUTCOME_FAILED => Self::Failed,
            _ => Self::Running,
        }
    }
}

/// Per-generation process signal shared between the STA COM callback and async
/// teardown waiters.
pub(crate) struct WebView2ProcessSignal {
    pub pid: u32,
    outcome: AtomicU8,
    #[cfg_attr(not(windows), allow(dead_code))]
    notify: Notify,
}

impl WebView2ProcessSignal {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn new(pid: u32) -> Self {
        Self {
            pid,
            outcome: AtomicU8::new(EXIT_OUTCOME_RUNNING),
            notify: Notify::new(),
        }
    }

    /// Current observed exit outcome.
    pub(crate) fn outcome(&self) -> WebView2ExitOutcome {
        WebView2ExitOutcome::from_raw(self.outcome.load(Ordering::Acquire))
    }
}

/// Explicit cause when teardown cannot prove clean WebView2 storage flush.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnverifiedFlushReason {
    UndestroyedWindows(Vec<String>),
    RegistrationFailed(Vec<WebView2Udf>),
    AbnormalBrowserExit(Vec<(WebView2Udf, u32)>),
    FlushTimeout(Vec<(WebView2Udf, u32)>),
}

/// Result of post-teardown flush verification across both WebView2 UDFs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TeardownFlushProof {
    VerifiedClean,
    Unverified(UnverifiedFlushReason),
}

/// Platform-neutral state machine tracking WebView2 browser processes across
/// both `WebView2Udf::Workspace` and `WebView2Udf::Launcher` plus persistent
/// keep-promised tracking until a `VerifiedClean` exit proves flush.
#[derive(Default)]
pub(crate) struct WebView2FlushTracker {
    #[cfg_attr(not(windows), allow(dead_code))]
    next_generation: AtomicU64,
    processes: Mutex<HashMap<(WebView2Udf, u64), Arc<WebView2ProcessSignal>>>,
    workspace_registration_failed: AtomicBool,
    launcher_registration_failed: AtomicBool,
    keep_promised_since_verified_exit: AtomicBool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl WebView2FlushTracker {
    /// Record that recovery copies were promised (or flushed via `--force`)
    /// and require verified clean storage flush on subsequent shutdown.
    pub(crate) fn note_keep_promised(&self) {
        self.keep_promised_since_verified_exit
            .store(true, Ordering::Release);
    }

    /// Whether a prior keep-on-device or forced flush has not yet been followed
    /// by a `TeardownFlushProof::VerifiedClean` teardown.
    pub(crate) fn keep_promised_since_verified_exit(&self) -> bool {
        self.keep_promised_since_verified_exit
            .load(Ordering::Acquire)
    }

    /// Combine the current shutdown's keep flag with the persistent latch.
    pub(crate) fn effective_keep_promised(&self, op_keep_promised: bool) -> bool {
        op_keep_promised || self.keep_promised_since_verified_exit()
    }

    /// Whether a live running record already exists for `(udf, pid)`.
    pub(crate) fn has_running_process(&self, udf: WebView2Udf, pid: u32) -> bool {
        let map = lock_or_recover(&self.processes);
        map.iter().any(|((entry_udf, _), signal)| {
            *entry_udf == udf
                && signal.pid == pid
                && signal.outcome() == WebView2ExitOutcome::Running
        })
    }

    /// Return the subset of tracked `(udf, generation)` keys that are no longer
    /// `Running` and whose COM event subscriptions can safely be retired.
    pub(crate) fn settled_token_keys(
        &self,
        keys: impl IntoIterator<Item = (WebView2Udf, u64)>,
    ) -> Vec<(WebView2Udf, u64)> {
        let map = lock_or_recover(&self.processes);
        keys.into_iter()
            .filter(|key| {
                !map.get(key)
                    .is_some_and(|signal| signal.outcome() == WebView2ExitOutcome::Running)
            })
            .collect()
    }

    /// Track a browser process `(udf, pid)`, reusing an existing running entry
    /// for the same `(udf, pid)` if already tracked.
    #[cfg(test)]
    pub(crate) fn record_process(
        &self,
        udf: WebView2Udf,
        pid: u32,
    ) -> (u64, Arc<WebView2ProcessSignal>) {
        let mut map = lock_or_recover(&self.processes);
        if let Some((&(_, generation), signal)) = map.iter().find(|((entry_udf, _), signal)| {
            *entry_udf == udf
                && signal.pid == pid
                && signal.outcome() == WebView2ExitOutcome::Running
        }) {
            return (generation, Arc::clone(signal));
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let signal = Arc::new(WebView2ProcessSignal::new(pid));
        map.insert((udf, generation), Arc::clone(&signal));
        (generation, signal)
    }

    /// Insert a fresh generation for `(udf, pid)` only if no running entry for
    /// that `(udf, pid)` already exists.
    pub(crate) fn record_process_if_new(
        &self,
        udf: WebView2Udf,
        pid: u32,
    ) -> Option<(u64, Arc<WebView2ProcessSignal>)> {
        let mut map = lock_or_recover(&self.processes);
        let already_running = map.iter().any(|((entry_udf, _), signal)| {
            *entry_udf == udf
                && signal.pid == pid
                && signal.outcome() == WebView2ExitOutcome::Running
        });
        if already_running {
            return None;
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let signal = Arc::new(WebView2ProcessSignal::new(pid));
        map.insert((udf, generation), Arc::clone(&signal));
        Some((generation, signal))
    }

    /// Remove a generation whose event registration failed so `wait_all_exits`
    /// never stalls on an unregistered callback.
    pub(crate) fn remove_process(&self, udf: WebView2Udf, generation: u64) {
        let mut map = lock_or_recover(&self.processes);
        map.remove(&(udf, generation));
    }

    /// Record that COM event registration failed for `udf`.
    pub(crate) fn mark_registration_failed(&self, udf: WebView2Udf) {
        match udf {
            WebView2Udf::Workspace => self
                .workspace_registration_failed
                .store(true, Ordering::Release),
            WebView2Udf::Launcher => self
                .launcher_registration_failed
                .store(true, Ordering::Release),
        }
    }

    /// Record a `BrowserProcessExited` event for `(udf, generation)`.
    ///
    /// Ignores callbacks whose `exited_pid` does not match the tracked PID to
    /// guard against reused OS process ids. Returns `true` when matched.
    pub(crate) fn record_process_exit(
        &self,
        udf: WebView2Udf,
        generation: u64,
        exited_pid: u32,
        normal: bool,
    ) -> bool {
        let signal = {
            let map = lock_or_recover(&self.processes);
            map.get(&(udf, generation)).cloned()
        };
        let Some(signal) = signal else {
            return false;
        };
        if signal.pid != exited_pid {
            return false;
        }
        let raw = if normal {
            EXIT_OUTCOME_NORMAL
        } else {
            EXIT_OUTCOME_FAILED
        };
        signal.outcome.store(raw, Ordering::Release);
        signal.notify.notify_waiters();
        true
    }

    /// Wait up to `timeout` for all currently tracked browser process
    /// generations to record an exit outcome.
    ///
    /// Arms `Notify::notified()` before checking `outcome` on every entry so no
    /// concurrent exit callback can be missed.
    pub(crate) async fn wait_all_exits(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        let signals: Vec<Arc<WebView2ProcessSignal>> = {
            let map = lock_or_recover(&self.processes);
            map.values().cloned().collect()
        };
        for signal in signals {
            let notified = signal.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if signal.outcome() != WebView2ExitOutcome::Running {
                continue;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
    }

    /// Evaluate the unified two-UDF `VerifiedClean` predicate.
    ///
    /// Returns `VerifiedClean` iff zero windows remain undestroyed, neither
    /// `Workspace` nor `Launcher` failed event registration, and every tracked
    /// generation across BOTH UDFs recorded `ExitOutcome::Normal`.
    pub(crate) fn evaluate(&self, undestroyed: &[String]) -> TeardownFlushProof {
        if !undestroyed.is_empty() {
            let mut sorted = undestroyed.to_vec();
            sorted.sort();
            return TeardownFlushProof::Unverified(UnverifiedFlushReason::UndestroyedWindows(
                sorted,
            ));
        }

        let mut failed_udfs = Vec::new();
        if self.workspace_registration_failed.load(Ordering::Acquire) {
            failed_udfs.push(WebView2Udf::Workspace);
        }
        if self.launcher_registration_failed.load(Ordering::Acquire) {
            failed_udfs.push(WebView2Udf::Launcher);
        }
        if !failed_udfs.is_empty() {
            return TeardownFlushProof::Unverified(UnverifiedFlushReason::RegistrationFailed(
                failed_udfs,
            ));
        }

        let mut abnormal = Vec::new();
        let mut running = Vec::new();
        {
            let map = lock_or_recover(&self.processes);
            for (&(udf, _), signal) in map.iter() {
                match signal.outcome() {
                    WebView2ExitOutcome::Normal => {}
                    WebView2ExitOutcome::Failed => abnormal.push((udf, signal.pid)),
                    WebView2ExitOutcome::Running => running.push((udf, signal.pid)),
                }
            }
        }
        if !abnormal.is_empty() {
            abnormal.sort();
            return TeardownFlushProof::Unverified(UnverifiedFlushReason::AbnormalBrowserExit(
                abnormal,
            ));
        }
        if !running.is_empty() {
            running.sort();
            return TeardownFlushProof::Unverified(UnverifiedFlushReason::FlushTimeout(running));
        }
        TeardownFlushProof::VerifiedClean
    }

    /// Evaluate flush proof and clear `keep_promised_since_verified_exit`
    /// strictly and only on `TeardownFlushProof::VerifiedClean`.
    pub(crate) fn evaluate_and_update_keep_flag(
        &self,
        undestroyed: &[String],
    ) -> TeardownFlushProof {
        let proof = self.evaluate(undestroyed);
        if proof == TeardownFlushProof::VerifiedClean {
            self.keep_promised_since_verified_exit
                .store(false, Ordering::Release);
        }
        proof
    }
}

/// Windows COM integration querying `ICoreWebView2Environment5` and watching
/// `BrowserProcessExited` across both workspace and launcher WebView2 UDFs.
#[cfg(windows)]
pub(crate) mod webview2_windows {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::{align_of, size_of};
    use std::ptr::NonNull;
    use std::sync::Arc;

    use webview2_com::BrowserProcessExitedEventHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2BrowserProcessExitedEventArgs, ICoreWebView2Environment,
        ICoreWebView2Environment5, COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND_FAILED,
        COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND_NORMAL,
    };

    use super::{WebView2FlushTracker, WebView2Udf};

    // IID for ICoreWebView2Environment5 (`319e423d-e0d7-4b8d-9254-ae9475de9b17`).
    const IID_ICOREWEBVIEW2_ENVIRONMENT5: windows_sys::core::GUID =
        windows_sys::core::GUID::from_u128(0x319e423d_e0d7_4b8d_9254_ae9475de9b17);

    // Compile-time layout guard ensuring both COM wrappers match a single
    // non-null COM interface pointer.
    const _: () = assert!(
        size_of::<ICoreWebView2Environment>() == size_of::<NonNull<c_void>>()
            && align_of::<ICoreWebView2Environment>() == align_of::<NonNull<c_void>>()
            && size_of::<ICoreWebView2Environment5>() == size_of::<NonNull<c_void>>()
            && align_of::<ICoreWebView2Environment5>() == align_of::<NonNull<c_void>>()
    );

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface: unsafe extern "system" fn(
            *mut c_void,
            *const windows_sys::core::GUID,
            *mut *mut c_void,
        ) -> windows_sys::core::HRESULT,
        _add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        _release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    thread_local! {
        /// STA-thread COM environment references and event tokens for active
        /// `BrowserProcessExited` subscriptions. Retired on process exit,
        /// generation replacement, timeout, or teardown completion.
        static WEBVIEW2_ENV_TOKENS: RefCell<
            HashMap<(WebView2Udf, u64), (ICoreWebView2Environment5, i64)>,
        > = RefCell::new(HashMap::new());
    }

    fn query_environment5(env: &ICoreWebView2Environment) -> Option<ICoreWebView2Environment5> {
        // SAFETY: `ICoreWebView2Environment` is `#[repr(transparent)]` over
        // `NonNull<c_void>` referencing a live COM object whose vtable starts
        // with `IUnknownVtbl`. `QueryInterface` returns an `AddRef`'d
        // `ICoreWebView2Environment5` pointer on `hr >= 0`, whose ownership is
        // transferred to the returned wrapper.
        unsafe {
            let raw_env: *mut c_void =
                *(env as *const ICoreWebView2Environment as *const *mut c_void);
            if raw_env.is_null() {
                return None;
            }
            let vtbl = *(raw_env as *const *const IUnknownVtbl);
            if vtbl.is_null() {
                return None;
            }
            let mut out: *mut c_void = std::ptr::null_mut();
            let hr = ((*vtbl).query_interface)(raw_env, &IID_ICOREWEBVIEW2_ENVIRONMENT5, &mut out);
            if hr < 0 {
                tracing::warn!(hr, "QueryInterface(ICoreWebView2Environment5) failed");
                return None;
            }
            let non_null = NonNull::new(out)?;
            Some(std::mem::transmute::<
                NonNull<c_void>,
                ICoreWebView2Environment5,
            >(non_null))
        }
    }

    /// Subscribe to `BrowserProcessExited` for a live WebView2 environment on
    /// the UI thread.
    pub(crate) fn register_environment(
        tracker: &Arc<WebView2FlushTracker>,
        udf: WebView2Udf,
        env: &ICoreWebView2Environment,
        core: &ICoreWebView2,
    ) {
        let mut pid: u32 = 0;
        // SAFETY: `core` is a live `ICoreWebView2` accessed on its owning STA thread.
        if let Err(error) = unsafe { core.BrowserProcessId(&mut pid) } {
            tracing::warn!(?udf, error = ?error, "reading WebView2 BrowserProcessId failed");
            tracker.mark_registration_failed(udf);
            return;
        }
        if pid == 0 {
            tracing::warn!(?udf, "WebView2 BrowserProcessId returned 0");
            tracker.mark_registration_failed(udf);
            return;
        }
        if tracker.has_running_process(udf, pid) {
            return;
        }
        let Some(env5) = query_environment5(env) else {
            tracker.mark_registration_failed(udf);
            return;
        };
        let Some((generation, _signal)) = tracker.record_process_if_new(udf, pid) else {
            return;
        };
        let tracker_for_cb = Arc::clone(tracker);
        let handler = BrowserProcessExitedEventHandler::create(Box::new(
            move |_sender, args: Option<ICoreWebView2BrowserProcessExitedEventArgs>| {
                if let Some(args) = args {
                    let mut exited_pid: u32 = 0;
                    let mut kind = COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND_FAILED;
                    // SAFETY: `args` is a live COM event args instance passed
                    // by WebView2 during `BrowserProcessExited`.
                    let pid_ok = unsafe { args.BrowserProcessId(&mut exited_pid) }.is_ok();
                    let kind_ok = unsafe { args.BrowserProcessExitKind(&mut kind) }.is_ok();
                    if pid_ok && kind_ok {
                        let normal = kind == COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND_NORMAL;
                        if tracker_for_cb.record_process_exit(udf, generation, exited_pid, normal) {
                            retire_token_on_main(udf, generation);
                        }
                    }
                }
                Ok(())
            },
        ));
        let mut token: i64 = 0;
        // SAFETY: `env5` is live on its owning STA thread and `handler` is a
        // COM-counted event sink.
        if let Err(error) = unsafe { env5.add_BrowserProcessExited(&handler, &mut token) } {
            tracing::warn!(?udf, pid, error = ?error, "add_BrowserProcessExited failed");
            tracker.remove_process(udf, generation);
            tracker.mark_registration_failed(udf);
            return;
        }
        WEBVIEW2_ENV_TOKENS.with(|tokens| {
            let mut map = tokens.borrow_mut();
            if let Some((old_env5, old_token)) = map.insert((udf, generation), (env5, token)) {
                // SAFETY: retiring a superseded registration on the owning STA thread.
                let _ = unsafe { old_env5.remove_BrowserProcessExited(old_token) };
            }
        });
    }

    /// Register a Tauri workspace window's WebView2 process (workspace UDF).
    pub(crate) fn register_tauri_window(
        tracker: &Arc<WebView2FlushTracker>,
        window: &tauri::WebviewWindow,
    ) {
        let tracker_for_wv = Arc::clone(tracker);
        let res = window.with_webview(move |platform_wv| {
            let env = platform_wv.environment();
            let controller = platform_wv.controller();
            // SAFETY: `controller` is live on the UI thread inside `with_webview`.
            match unsafe { controller.CoreWebView2() } {
                Ok(core) => {
                    register_environment(&tracker_for_wv, WebView2Udf::Workspace, &env, &core)
                }
                Err(error) => {
                    tracing::warn!(error = ?error, "reading CoreWebView2 from controller failed");
                    tracker_for_wv.mark_registration_failed(WebView2Udf::Workspace);
                }
            }
        });
        if let Err(error) = res {
            tracing::warn!(error = %error, "scheduling WebView2 registration failed");
            tracker.mark_registration_failed(WebView2Udf::Workspace);
        }
    }

    /// Register a child `wry::WebView` process (launcher UDF).
    pub(crate) fn register_wry_webview(
        tracker: &Arc<WebView2FlushTracker>,
        udf: WebView2Udf,
        webview: &wry::WebView,
    ) {
        use wry::WebViewExtWindows;
        let env = webview.environment();
        let core = webview.webview();
        register_environment(tracker, udf, &env, &core);
    }

    /// Retire one `BrowserProcessExited` token on the main STA thread.
    pub(crate) fn retire_token_on_main(udf: WebView2Udf, generation: u64) {
        WEBVIEW2_ENV_TOKENS.with(|tokens| {
            if let Ok(mut map) = tokens.try_borrow_mut() {
                if let Some((env5, token)) = map.remove(&(udf, generation)) {
                    // SAFETY: `env5` and `token` belong to this STA thread.
                    let _ = unsafe { env5.remove_BrowserProcessExited(token) };
                }
            }
        });
    }

    /// Retire COM `BrowserProcessExited` tokens ONLY for generations that are
    /// no longer `Running`, retaining subscriptions for still-running browser
    /// processes so late exits after a flush timeout are still observed.
    pub(crate) fn retire_settled_tokens_on_main(tracker: &WebView2FlushTracker) {
        WEBVIEW2_ENV_TOKENS.with(|tokens| {
            if let Ok(mut map) = tokens.try_borrow_mut() {
                let settled = tracker.settled_token_keys(map.keys().copied());
                for key in settled {
                    if let Some((env5, token)) = map.remove(&key) {
                        // SAFETY: every stored environment/token belongs to this STA thread.
                        let _ = unsafe { env5.remove_BrowserProcessExited(token) };
                    }
                }
            }
        });
    }

    /// Retire every active `BrowserProcessExited` token on the main STA thread.
    pub(crate) fn retire_all_tokens_on_main() {
        WEBVIEW2_ENV_TOKENS.with(|tokens| {
            if let Ok(mut map) = tokens.try_borrow_mut() {
                for (_, (env5, token)) in map.drain() {
                    // SAFETY: every stored environment/token belongs to this STA thread.
                    let _ = unsafe { env5.remove_BrowserProcessExited(token) };
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Aggregate state bundle for AppState
// ---------------------------------------------------------------------------

/// Tracks a `SettledInert` surface that keeps device recovery copies after its
/// close barrier ends, so watcher teardown closes it gracefully instead of
/// destroying the webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeptInertSurface {
    native_incarnation: u64,
    started_gen: u64,
    graceful_close_requested: bool,
}

/// Cohesive bundle of close-preflight, shutdown, admission, destroy-barrier,
/// and WebView2 flush state mounted on `AppState`.
#[derive(Default)]
pub(crate) struct ClosePreflightState {
    pub(crate) registry: ClosePreflightRegistry,
    pub(crate) claims: Arc<WindowClaims>,
    pub(crate) connection_admission: Arc<ConnectionAdmission>,
    pub(crate) shutdown: Arc<Mutex<ShutdownCoordinator>>,
    pub(crate) destroy_barriers: DestroyBarrierHub,
    pub(crate) webview2: Arc<WebView2FlushTracker>,
    pub(crate) shutdown_admission_sealed: AtomicBool,
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", windows)),
        allow(dead_code)
    )]
    pub(crate) upgrade_state: Mutex<UpgradeState>,
    unprevented_closes: Mutex<HashSet<String>>,
    kept_inert_surfaces: Mutex<HashMap<String, KeptInertSurface>>,
    #[cfg(test)]
    workspace_snapshot_observations: Mutex<Vec<(ShutdownPhase, bool)>>,
}

impl ClosePreflightState {
    /// Mark `label` so its next `CloseRequested` event passes through without
    /// `prevent_close()` after preflight commit.
    pub(crate) fn mark_unprevented_close(&self, label: &str) {
        lock_or_recover(&self.unprevented_closes).insert(label.to_string());
    }

    /// Consume a one-shot unprevented-close bypass marker for `label`.
    pub(crate) fn take_unprevented_close(&self, label: &str) -> bool {
        lock_or_recover(&self.unprevented_closes).remove(label)
    }

    /// The barrier is armed before the discard wakes a watcher, and lasts
    /// beyond consumption of the one-shot CloseRequested bypass. Only the
    /// barrier owner may force a stalled graceful close to finish. A kept
    /// inert surface that already requested graceful close also stays pending
    /// until the window is destroyed or replaced.
    pub(crate) fn graceful_close_pending(&self, label: &str) -> bool {
        if self.has_unprevented_close(label) {
            return true;
        }
        let identity = self
            .registry
            .snapshot_window(label)
            .map(|doc| (doc.native_incarnation, doc.started_gen));
        if lock_or_recover(&self.destroy_barriers.barriers)
            .values()
            .any(|barrier| barrier.is_pending_matching(label, identity))
        {
            return true;
        }
        identity.is_some_and(|(native_incarnation, started_gen)| {
            lock_or_recover(&self.kept_inert_surfaces)
                .get(label)
                .is_some_and(|surface| {
                    surface.native_incarnation == native_incarnation
                        && surface.started_gen == started_gen
                        && surface.graceful_close_requested
                })
        })
    }

    /// Record a `SettledInert` surface that keeps device recovery copies so
    /// later watcher teardown closes it gracefully instead of destroying it.
    pub(crate) fn record_kept_inert_surface(
        &self,
        label: &str,
        native_incarnation: u64,
        started_gen: u64,
    ) {
        let matches_inert = self.registry.snapshot_window(label).is_some_and(|snap| {
            snap.native_incarnation == native_incarnation
                && snap.started_gen == started_gen
                && matches!(snap.support, DocumentSupport::SettledInert)
        });
        if !matches_inert {
            return;
        }
        let mut surfaces = lock_or_recover(&self.kept_inert_surfaces);
        if surfaces.get(label).is_some_and(|entry| {
            entry.native_incarnation == native_incarnation && entry.started_gen == started_gen
        }) {
            return;
        }
        surfaces.insert(
            label.to_string(),
            KeptInertSurface {
                native_incarnation,
                started_gen,
                graceful_close_requested: false,
            },
        );
    }

    /// Claim the single graceful-close request for a tracked kept-inert
    /// surface, pruning stale entries that no longer match the live
    /// `SettledInert` document.
    pub(crate) fn claim_kept_inert_graceful_close(&self, label: &str) -> Option<(u64, u64)> {
        let snap = self.registry.snapshot_window(label);
        let mut surfaces = lock_or_recover(&self.kept_inert_surfaces);
        let entry = *surfaces.get(label)?;
        let matches_inert = snap.is_some_and(|s| {
            s.native_incarnation == entry.native_incarnation
                && s.started_gen == entry.started_gen
                && matches!(s.support, DocumentSupport::SettledInert)
        });
        if !matches_inert {
            surfaces.remove(label);
            return None;
        }
        if entry.graceful_close_requested {
            return None;
        }
        if let Some(slot) = surfaces.get_mut(label) {
            slot.graceful_close_requested = true;
        }
        Some((entry.native_incarnation, entry.started_gen))
    }

    /// Clear any kept-inert entry for `label`, scoped to `incarnation` when
    /// provided so stale lifecycle events cannot remove a newer surface.
    pub(crate) fn clear_kept_inert_surface(&self, label: &str, incarnation: Option<u64>) {
        let mut surfaces = lock_or_recover(&self.kept_inert_surfaces);
        let should_remove = surfaces
            .get(label)
            .is_some_and(|entry| incarnation.is_none_or(|inc| entry.native_incarnation == inc));
        if should_remove {
            surfaces.remove(label);
        }
    }

    /// Clear the in-flight graceful-close flag for a matching kept-inert
    /// surface when both graceful close and fallback destroy fail so a later
    /// pass can retry.
    pub(crate) fn reset_kept_inert_graceful_close(
        &self,
        label: &str,
        native_incarnation: u64,
        started_gen: u64,
    ) {
        let mut surfaces = lock_or_recover(&self.kept_inert_surfaces);
        if let Some(entry) = surfaces.get_mut(label) {
            if entry.native_incarnation == native_incarnation && entry.started_gen == started_gen {
                entry.graceful_close_requested = false;
            }
        }
    }

    /// Whether `label` holds an unprevented-close bypass marker.
    pub(crate) fn has_unprevented_close(&self, label: &str) -> bool {
        lock_or_recover(&self.unprevented_closes).contains(label)
    }

    /// Whether whole-app shutdown has sealed window, reload, and launcher
    /// admission on the main thread.
    pub(crate) fn is_shutdown_admission_sealed(&self) -> bool {
        self.shutdown_admission_sealed.load(Ordering::Acquire)
    }

    /// Seal whole-app admission on the main thread.
    pub(crate) fn seal_shutdown_admission(&self) {
        self.shutdown_admission_sealed
            .store(true, Ordering::Release);
    }

    /// Unseal whole-app admission when shutdown aborts before `Draining`.
    pub(crate) fn unseal_shutdown_admission(&self) {
        self.shutdown_admission_sealed
            .store(false, Ordering::Release);
    }

    /// Whether whole-app shutdown is currently in `Draining` or `Exiting`.
    pub(crate) fn is_draining_or_exiting(&self) -> bool {
        lock_or_recover(&self.shutdown).is_draining_or_exiting()
    }

    /// Reserve a new window incarnation before constructing `WebviewWindowBuilder`.
    pub(crate) fn reserve_window(&self, label: &str) -> u64 {
        let incarnation = self.registry.reserve_incarnation(label);
        lock_or_recover(&self.kept_inert_surfaces).remove(label);
        incarnation
    }

    /// Release a reserved incarnation when `WebviewWindowBuilder::build()` fails.
    pub(crate) fn release_window(&self, label: &str, incarnation: u64) -> bool {
        let released = self.registry.release_incarnation(label, incarnation);
        if released {
            self.clear_kept_inert_surface(label, Some(incarnation));
        }
        released
    }

    /// Record the shutdown phase and admission-seal state observed at the start
    /// of a workspace snapshot during tests.
    #[cfg(test)]
    pub(crate) fn record_workspace_snapshot_observation(&self) {
        let phase = lock_or_recover(&self.shutdown).phase().clone();
        let sealed = self.is_shutdown_admission_sealed();
        lock_or_recover(&self.workspace_snapshot_observations).push((phase, sealed));
    }

    /// No-op outside test builds.
    #[cfg(not(test))]
    #[inline]
    pub(crate) fn record_workspace_snapshot_observation(&self) {}

    /// Return the `(phase, admission_sealed)` observations recorded whenever
    /// workspace snapshotting ran.
    #[cfg(test)]
    pub(crate) fn workspace_snapshot_observations(&self) -> Vec<(ShutdownPhase, bool)> {
        lock_or_recover(&self.workspace_snapshot_observations).clone()
    }

    /// Propagate `PageLoadEvent::Started` to both the document registry and
    /// active window claims.
    pub(crate) fn on_page_load_started(&self, label: &str, incarnation: u64) -> Option<u64> {
        let new_started_gen = self.registry.on_page_load_started(label, incarnation)?;
        self.clear_kept_inert_surface(label, Some(incarnation));
        self.claims
            .invalidate_for_navigation(label, incarnation, new_started_gen);
        Some(new_started_gen)
    }

    /// Register a `DestroyBarrier` pinned to each label's current
    /// `(native_incarnation, started_gen)` snapshot so an overdue fallback
    /// never destroys a replacement window.
    pub(crate) fn register_destroy_barrier(
        &self,
        labels: impl IntoIterator<Item = String>,
    ) -> DestroyBarrierRegistration {
        let entries = labels.into_iter().map(|label| {
            let identity = self
                .registry
                .snapshot_window(&label)
                .map(|snap| (snap.native_incarnation, snap.started_gen));
            (label, identity)
        });
        self.destroy_barriers.register_with_identities(entries)
    }

    /// Propagate `WindowEvent::Destroyed` to the document registry, active
    /// claims, and all active destroy barriers.
    pub(crate) fn on_window_destroyed(&self, label: &str, incarnation: Option<u64>) -> bool {
        let removed = self.registry.on_window_destroyed(label, incarnation);
        if removed {
            self.clear_kept_inert_surface(label, incarnation);
            self.claims.invalidate_for_destroy(label, incarnation);
            self.destroy_barriers.mark_destroyed(label);
        }
        lock_or_recover(&self.unprevented_closes).remove(label);
        removed
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn sample_prepared(label: &str, short_lease_disarmed: bool) -> PreparedTarget {
        PreparedTarget {
            label: label.to_string(),
            native_incarnation: 1,
            started_gen: 1,
            operation_id: "op-1".to_string(),
            document_id: format!("doc-{label}"),
            intent: FinalizeIntent::KeepOnDevice,
            short_lease_disarmed,
            status: FinalizeStatus::FrozenOk,
            verified_targets: Vec::new(),
            needs_abort_restore: true,
        }
    }

    #[test]
    fn only_freeze_and_verify_names_its_report_and_leases_carry_six_seconds() {
        let targets = vec![VerifiedTarget {
            tab_id: "tab".to_string(),
            tab_lifetime_id: "life".to_string(),
            local_edit_revision: 3,
            copy_id: None,
            storage_key: None,
            revision: 0,
        }];
        let freeze = ClosePreflightFinalizeDetail::freeze_and_verify(
            "op".to_string(),
            "req".to_string(),
            "report-1".to_string(),
            "doc".to_string(),
            FinalizeIntent::Discard,
            false,
            4,
            vec!["life".to_string()],
            targets.clone(),
        );
        let wire = serde_json::to_value(&freeze).unwrap();
        assert_eq!(wire["reportRequestId"], "report-1");
        assert_eq!(wire["leaseMs"], 6000);
        assert_eq!(wire["deadHostBackstopMs"], 180_000);
        assert_eq!(
            serde_json::from_value::<ClosePreflightFinalizeDetail>(wire).unwrap(),
            freeze
        );

        let renew =
            ClosePreflightFinalizeDetail::renew_lease("op".into(), "req".into(), "doc".into());
        assert_eq!(serde_json::to_value(&renew).unwrap()["leaseMs"], 6000);
        let others = [
            ClosePreflightFinalizeDetail::commit_discard(
                "op".into(),
                "req".into(),
                "doc".into(),
                4,
                targets,
            ),
            renew,
            ClosePreflightFinalizeDetail::commit_point("op".into(), "req".into(), "doc".into()),
            ClosePreflightFinalizeDetail::resume_and_restore(
                "op".into(),
                "req".into(),
                "doc".into(),
            ),
        ];
        for detail in others {
            let wire = serde_json::to_value(&detail).unwrap();
            assert!(
                wire.get("reportRequestId").is_none(),
                "{:?} names a report request",
                detail.action
            );
            // A page reply without the field reads as no report request.
            assert_eq!(
                serde_json::from_value::<ClosePreflightFinalizeDetail>(wire).unwrap(),
                detail
            );
        }
    }

    #[test]
    fn hide_answers_and_consequences_cross_the_wire_as_bare_strings() {
        for (outcome, wire) in [
            (HideConfirmOutcome::KeptOpen, "kept_open"),
            (HideConfirmOutcome::HiddenLive, "hidden_live"),
            (HideConfirmOutcome::Departing, "departing"),
            (HideConfirmOutcome::Stale, "stale"),
            (HideConfirmOutcome::Cancelled, "cancelled"),
        ] {
            assert_eq!(
                serde_json::to_value(outcome).unwrap(),
                serde_json::json!(wire)
            );
        }
        for (consequence, wire) in [
            (HideClassification::KeptOpen, "kept_open"),
            (HideClassification::HiddenLive, "hidden_live"),
            (HideClassification::Departing, "departing"),
            (HideClassification::DetachTmux, "detach_tmux"),
        ] {
            assert_eq!(
                serde_json::to_value(consequence).unwrap(),
                serde_json::json!(wire)
            );
            assert_eq!(
                serde_json::from_value::<HideClassification>(serde_json::json!(wire)).unwrap(),
                consequence
            );
        }
    }

    #[test]
    fn a_local_proof_request_reads_the_pages_camel_case_shape_and_needs_every_field() {
        let wire = serde_json::json!({
            "documentId": "doc",
            "intent": "keep_on_device",
            "expectedDocumentEditRevision": 5,
            "expectedProtectedTabLifetimeIds": ["life"],
            "targets": [{
                "tabId": "tab",
                "tabLifetimeId": "life",
                "localEditRevision": 3,
                "copyId": null,
                "storageKey": null,
                "revision": 0
            }]
        });
        assert_eq!(
            serde_json::from_value::<LocalFinalizeArgs>(wire.clone()).unwrap(),
            LocalFinalizeArgs {
                document_id: "doc".to_string(),
                intent: FinalizeIntent::KeepOnDevice,
                expected_document_edit_revision: 5,
                expected_protected_tab_lifetime_ids: vec!["life".to_string()],
                targets: vec![VerifiedTarget {
                    tab_id: "tab".to_string(),
                    tab_lifetime_id: "life".to_string(),
                    local_edit_revision: 3,
                    copy_id: None,
                    storage_key: None,
                    revision: 0,
                }],
            }
        );
        let mut without_targets = wire;
        without_targets.as_object_mut().unwrap().remove("targets");
        assert!(
            serde_json::from_value::<LocalFinalizeArgs>(without_targets).is_err(),
            "a proof request without its targets read as an empty proof"
        );
    }

    #[test]
    fn canonical_wire_types_round_trip_and_default_short_lease_disarmed_false() {
        let reg = PageBridgeRegistration {
            replacement_generation: 3,
            latest_ready_sequence: Some(11),
        };
        let reg_json = serde_json::to_value(&reg).unwrap();
        assert_eq!(
            reg_json,
            serde_json::json!({
                "replacementGeneration": 3,
                "latestReadySequence": 11
            })
        );
        assert_eq!(
            serde_json::from_value::<PageBridgeRegistration>(reg_json).unwrap(),
            reg
        );

        let event = ClosePreflightEventDetail {
            request_id: "req-1".to_string(),
            document_id: Some("doc-1".to_string()),
            action: ClosePreflightAction::RestartUpdate,
            mode: ClosePreflightMode::ReportOnly,
            drain_ms: CLI_DRAIN_MS,
            active_transfer: ActiveTransferKind::Remote,
        };
        let event_json = serde_json::to_value(&event).unwrap();
        assert_eq!(event_json["action"], "restart_update");
        assert_eq!(event_json["mode"], "report_only");
        assert_eq!(event_json["drainMs"], 1000);
        assert_eq!(event_json["activeTransfer"], "remote");
        assert_eq!(
            serde_json::from_value::<ClosePreflightEventDetail>(event_json).unwrap(),
            event
        );

        // Omitting `shortLeaseDisarmed` must fail closed to `false`.
        let omitted: ClosePreflightFinalized = serde_json::from_value(serde_json::json!({
            "operationId": "op-1",
            "requestId": "req-2",
            "documentId": "doc-1",
            "status": "frozen_ok"
        }))
        .unwrap();
        assert!(!omitted.short_lease_disarmed);
        assert!(!omitted.is_ready_for_commit());

        let explicit_false: ClosePreflightFinalized = serde_json::from_value(serde_json::json!({
            "operationId": "op-1",
            "requestId": "req-2",
            "documentId": "doc-1",
            "status": "frozen_ok",
            "shortLeaseDisarmed": false
        }))
        .unwrap();
        assert!(!explicit_false.short_lease_disarmed);
        assert!(!explicit_false.is_ready_for_commit());

        // Out-of-operation discard/renew error carries `"not-frozen"`.
        let not_frozen: ClosePreflightFinalized = serde_json::from_value(serde_json::json!({
            "operationId": "op-1",
            "requestId": "req-3",
            "documentId": "doc-1",
            "status": "error",
            "reasons": ["not-frozen"]
        }))
        .unwrap();
        assert!(not_frozen.is_not_frozen_error());
        assert_eq!(
            classify_discard_reply(not_frozen),
            PrepareStepOutcome::Error {
                not_frozen: true,
                reasons: vec!["not-frozen".to_string()],
            }
        );

        // Duplicate discard returning `discarded_ok` with disarmed short lease
        // classifies cleanly as `Discarded`.
        let duplicate_discard: ClosePreflightFinalized =
            serde_json::from_value(serde_json::json!({
                "operationId": "op-1",
                "requestId": "req-4",
                "documentId": "doc-1",
                "status": "discarded_ok",
                "shortLeaseDisarmed": true,
                "verifiedTargets": [{
                    "tabId": "tab-1",
                    "tabLifetimeId": "life-1",
                    "localEditRevision": 4
                }]
            }))
            .unwrap();
        assert!(duplicate_discard.is_ready_for_commit());
        assert_eq!(
            classify_discard_reply(duplicate_discard),
            PrepareStepOutcome::Discarded {
                short_lease_disarmed: true,
                verified_targets: vec![VerifiedTarget {
                    tab_id: "tab-1".to_string(),
                    tab_lifetime_id: "life-1".to_string(),
                    local_edit_revision: 4,
                    copy_id: None,
                    storage_key: None,
                    revision: 0,
                }],
            }
        );

        // Armed lock-doubt refusal carries `"in-doubt"`.
        let in_doubt: ClosePreflightFinalized = serde_json::from_value(serde_json::json!({
            "operationId": "op-1",
            "requestId": "req-5",
            "documentId": "doc-1",
            "status": "remove_failed",
            "reasons": ["in-doubt"]
        }))
        .unwrap();
        assert!(in_doubt.is_in_doubt_failure());
        assert_eq!(
            classify_discard_reply(in_doubt),
            PrepareStepOutcome::RemoveFailed {
                in_doubt: true,
                reasons: vec!["in-doubt".to_string()],
            }
        );

        assert_eq!(
            serde_json::to_value(TmuxDetachOutcome::Detached).unwrap(),
            serde_json::json!({ "outcome": "detached" })
        );
        assert_eq!(
            serde_json::to_value(LeaveOutcome::StayedOnPage {
                reason: "user_cancelled".to_string()
            })
            .unwrap(),
            serde_json::json!({ "outcome": "stayed_on_page", "reason": "user_cancelled" })
        );
        assert_eq!(
            serde_json::to_value(UpdateRestartOutcome::Busy).unwrap(),
            serde_json::json!({ "outcome": "busy" })
        );
    }

    #[test]
    fn commit_gate_rejects_omitted_or_false_short_lease_disarmed_and_fans_out_restore() {
        let now = Instant::now();
        let prepared = vec![
            sample_prepared("local::w-1", true),
            sample_prepared("local::w-2", false),
        ];
        assert_eq!(
            verify_commit_gate(
                &prepared,
                false,
                None,
                Some(now + Duration::from_secs(10)),
                now
            ),
            Err(CommitGateRefusal::ShortLeaseNotDisarmed {
                labels: vec!["local::w-2".to_string()],
            })
        );
        let fanout = abort_restore_fanout(&prepared);
        assert_eq!(fanout.len(), 2);
        assert!(fanout
            .iter()
            .all(|(_, d)| d.action == FinalizeAction::ResumeAndRestore));
    }

    #[test]
    fn semver_hint_handles_prereleases_and_invalid_strings() {
        assert_eq!(is_older_than_0_140(Some("0.139.0")), Some(true));
        assert_eq!(is_older_than_0_140(Some("0.139.9-rc1")), Some(true));
        assert_eq!(is_older_than_0_140(Some("0.140.0-rc0")), Some(false));
        assert_eq!(is_older_than_0_140(Some("0.140.0-dev")), Some(false));
        assert_eq!(is_older_than_0_140(Some("0.140.0")), Some(false));
        assert_eq!(is_older_than_0_140(Some("1.0.0")), Some(false));
        assert_eq!(is_older_than_0_140(Some("0.139foo")), None);
        assert_eq!(is_older_than_0_140(Some("bad")), None);
        assert_eq!(is_older_than_0_140(Some("")), None);
        assert_eq!(is_older_than_0_140(None), None);
    }

    #[test]
    fn document_support_is_monotonic_remote_only_for_legacy_and_retained_across_dispatch() {
        let registry = ClosePreflightRegistry::default();

        // Local windows never transition to LegacyBootIpc.
        let local_inc = registry.reserve_incarnation("local::w-1");
        assert_eq!(
            registry.record_native_vocabulary("local::w-1", false, None),
            DocumentSupport::Unregistered
        );
        assert_eq!(
            registry.support_for_window("local::w-1", WindowSurfaceClass::LocalWorkspace),
            SupportClassification::Unverified(UnverifiedReason::BootingOrHung)
        );

        // Register, then dispatch navigation without PageLoadEvent::Started:
        // DocumentSupport and started_gen remain intact until Started fires.
        registry
            .register_page("local::w-1", "doc-a".to_string(), 1)
            .unwrap();
        assert!(registry.on_navigation_dispatched("local::w-1", Some(local_inc)));
        let snap = registry.snapshot_window("local::w-1").unwrap();
        assert_eq!(snap.dispatch_gen, 1);
        assert_eq!(snap.started_gen, 0);
        assert_eq!(
            snap.support,
            DocumentSupport::Registered {
                document_id: "doc-a".to_string(),
                protocol_version: 1,
            }
        );

        // Idempotent native_vocabulary(Some(1)) after registration stays Registered.
        assert_eq!(
            registry.record_native_vocabulary("local::w-1", false, Some(1)),
            DocumentSupport::Registered {
                document_id: "doc-a".to_string(),
                protocol_version: 1,
            }
        );

        // Conflicting document_id on same navigation latches ConflictUnverified.
        assert!(registry
            .register_page("local::w-1", "doc-b".to_string(), 1)
            .is_err());
        assert_eq!(
            registry.snapshot_window("local::w-1").unwrap().support,
            DocumentSupport::ConflictUnverified
        );
        assert_eq!(
            reload_preflight_policy(&DocumentSupport::ConflictUnverified),
            ReloadPreflightPolicy::FailClosedConflict
        );
        assert_eq!(
            reload_preflight_policy(&DocumentSupport::Unregistered),
            ReloadPreflightPolicy::BypassToReload
        );

        // PageLoadEvent::Started advances started_gen past dispatch_gen and
        // resets DocumentSupport to Unregistered.
        assert_eq!(
            registry.on_page_load_started("local::w-1", local_inc),
            Some(2)
        );
        let after_start = registry.snapshot_window("local::w-1").unwrap();
        assert_eq!(after_start.started_gen, 2);
        assert_eq!(after_start.dispatch_gen, 2);
        assert_eq!(after_start.support, DocumentSupport::Unregistered);

        // Remote window transitions cleanly to LegacyBootIpc on native_vocabulary(None),
        // and conflicts if later declared current on the same navigation.
        let _remote_inc = registry.reserve_incarnation("lib-1::w-1");
        assert_eq!(
            registry.record_native_vocabulary("lib-1::w-1", true, None),
            DocumentSupport::LegacyBootIpc
        );
        assert_eq!(
            registry.support_for_window("lib-1::w-1", WindowSurfaceClass::RemoteWorkspace),
            SupportClassification::UnsupportedOlder
        );
        assert_eq!(
            registry.record_native_vocabulary("lib-1::w-1", true, Some(1)),
            DocumentSupport::ConflictUnverified
        );
        assert_eq!(
            registry.support_for_window("lib-1::w-1", WindowSurfaceClass::RemoteWorkspace),
            SupportClassification::Unverified(UnverifiedReason::ConflictingSupport)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn boot_evidence_wait_fails_closed_even_with_older_version_hint() {
        let registry = ClosePreflightRegistry::default();
        let _inc = registry.reserve_incarnation("lib-dev::w-1");

        // Even with a 0.139.0 version hint, expiring while still Unregistered
        // must fail closed to Unverified(BootingOrHung), never UnsupportedOlder.
        let outcome = registry
            .await_boot_evidence(
                "lib-dev::w-1",
                WindowSurfaceClass::RemoteWorkspace,
                Some("0.139.0"),
                None,
            )
            .await;
        assert_eq!(
            outcome,
            SupportClassification::Unverified(UnverifiedReason::BootingOrHung)
        );

        // When document-bound LegacyBootIpc arrives during the wait window, it
        // wakes immediately and classifies as UnsupportedOlder.
        let reg_clone = registry.clone();
        let waiter = tokio::spawn(async move {
            reg_clone
                .await_boot_evidence(
                    "lib-dev::w-1",
                    WindowSurfaceClass::RemoteWorkspace,
                    Some("0.139.0"),
                    None,
                )
                .await
        });
        tokio::task::yield_now().await;
        registry.record_native_vocabulary("lib-dev::w-1", true, None);
        assert_eq!(
            waiter.await.unwrap(),
            SupportClassification::UnsupportedOlder
        );
    }

    #[test]
    fn hide_consequence_prioritizes_missing_watcher_view_over_active_transfer() {
        assert_eq!(
            classify_hide_consequence("lib-abc::w-1", false, true, false),
            HideConsequence::NoOpKeptOpen
        );
        assert_eq!(
            classify_hide_consequence("lib-abc::w-1", true, true, false),
            HideConsequence::LiveInPlace
        );
        assert_eq!(
            classify_hide_consequence("lib-abc::w-1", true, false, false),
            HideConsequence::DestructiveTeardown
        );
        assert_eq!(
            classify_hide_consequence("control-terminal-ds1", false, false, false),
            HideConsequence::LiveInPlace
        );
        assert_eq!(
            classify_hide_consequence("lib-abc::w-1", true, true, true),
            HideConsequence::DestructiveTeardown
        );
    }

    #[test]
    fn macos_should_terminate_covers_all_six_arms_and_menu_quit_dock_race() {
        let claims = Arc::new(WindowClaims::default());

        // Arm 1: Exiting(Exit | MacOsTerminateReply) -> TerminateNow (1).
        let mut coord = ShutdownCoordinator {
            phase: ShutdownPhase::Exiting {
                action: ShutdownTargetAction::Exit(0),
            },
        };
        assert_eq!(
            decide_macos_should_terminate(&mut coord, &claims, Uuid::new_v4()),
            MacTerminateDecision::TerminateNow
        );

        // Arm 2: Exiting(Restart) -> TerminateCancel (0).
        let mut coord = ShutdownCoordinator {
            phase: ShutdownPhase::Exiting {
                action: ShutdownTargetAction::Restart,
            },
        };
        assert_eq!(
            decide_macos_should_terminate(&mut coord, &claims, Uuid::new_v4()),
            MacTerminateDecision::TerminateCancel {
                raise_label: None,
                notify_busy: false,
            }
        );

        // Arm 3: Draining(Restart) -> upgrades to MacOsTerminateReply, Later (2).
        let mut coord = ShutdownCoordinator {
            phase: ShutdownPhase::Draining {
                action: ShutdownTargetAction::Restart,
                keep_promised: true,
                macos_terminate_replies_pending: 0,
            },
        };
        assert_eq!(
            decide_macos_should_terminate(&mut coord, &claims, Uuid::new_v4()),
            MacTerminateDecision::TerminateLater {
                start_quit: false,
                op_id: None,
                focus_label: None,
            }
        );
        assert_eq!(
            coord.finish_draining_to_exiting(),
            Some((ShutdownTargetAction::MacOsTerminateReply, 1))
        );

        // Arm 4: Menu Quit active + Dock Quit coalesces and latches
        // `macos_terminate_owned = true`, forcing `MacOsTerminateReply` at commit.
        let mut coord = ShutdownCoordinator::default();
        let menu_op = Uuid::new_v4();
        coord
            .try_begin_quit_preflight(&claims, menu_op, ShutdownTargetAction::Exit(0))
            .unwrap();
        coord.set_active_quit_focus_label(menu_op, Some("local::w-1".to_string()));
        assert_eq!(
            decide_macos_should_terminate(&mut coord, &claims, Uuid::new_v4()),
            MacTerminateDecision::TerminateLater {
                start_quit: false,
                op_id: Some(menu_op),
                focus_label: Some("local::w-1".to_string()),
            }
        );
        assert!(
            matches!(
                coord.phase(),
                ShutdownPhase::Running {
                    active_quit: Some(ActiveQuitPreflight {
                        macos_terminate_owned: true,
                        macos_terminate_replies_pending: 1,
                        ..
                    })
                }
            ),
            "coalesced Dock Quit must latch macos_terminate_owned on active quit: {:?}",
            coord.phase()
        );
        let guard = claims
            .claim_single(
                "local::w-1".to_string(),
                WindowClaim {
                    op_id: menu_op,
                    kind: ClaimKind::Quit,
                    native_incarnation: 1,
                    document_id: Some("doc-local::w-1".to_string()),
                    started_gen: 1,
                    invalidation: ClaimInvalidation::Active,
                },
            )
            .unwrap();
        let now = Instant::now();
        let committed = coord
            .try_commit_quit_draining(
                &claims,
                menu_op,
                &[("local::w-1".to_string(), 1, 1)],
                &["local::w-1".to_string()],
                &[sample_prepared("local::w-1", true)],
                false,
                None,
                Some(now + Duration::from_secs(10)),
                now,
            )
            .unwrap();
        assert!(committed.macos_terminate_owned);
        assert_eq!(
            committed.final_action,
            ShutdownTargetAction::MacOsTerminateReply
        );
        assert!(!coord.allows_tauri_exit_requested());
        assert_eq!(
            coord.finish_draining_to_exiting(),
            Some((ShutdownTargetAction::MacOsTerminateReply, 1))
        );
        assert!(!coord.allows_tauri_exit_requested());
        drop(guard);

        // Arm 5: Running(idle) with non-quit WindowClaim -> TerminateCancel (0),
        // zero pending replies, returns holder label to raise.
        let mut coord = ShutdownCoordinator::default();
        let single_guard = claims
            .claim_single(
                "local::red-dot".to_string(),
                WindowClaim {
                    op_id: Uuid::new_v4(),
                    kind: ClaimKind::SingleClose,
                    native_incarnation: 2,
                    document_id: None,
                    started_gen: 1,
                    invalidation: ClaimInvalidation::Active,
                },
            )
            .unwrap();
        let arm5 = decide_macos_should_terminate(&mut coord, &claims, Uuid::new_v4());
        assert_eq!(
            arm5,
            MacTerminateDecision::TerminateCancel {
                raise_label: Some("local::red-dot".to_string()),
                notify_busy: true,
            }
        );
        assert_eq!(arm5.reply_code(), 0);
        assert_eq!(coord.phase(), &ShutdownPhase::Running { active_quit: None });
        drop(single_guard);

        // Arm 6: Running(idle) with no claims -> starts quit owning MacTerminateClaim.
        let shutdown = Arc::new(Mutex::new(ShutdownCoordinator::default()));
        let dock_op = Uuid::new_v4();
        let decision = {
            let mut guard = shutdown.lock().unwrap();
            decide_macos_should_terminate(&mut guard, &claims, dock_op)
        };
        assert_eq!(
            decision,
            MacTerminateDecision::TerminateLater {
                start_quit: true,
                op_id: Some(dock_op),
                focus_label: None,
            }
        );
        // Unwinding drop of MacTerminateClaim discharges reply(false) exact-once.
        let reply_count = Arc::new(AtomicUsize::new(0));
        let last_reply = Arc::new(AtomicBool::new(true));
        let rc = Arc::clone(&reply_count);
        let lr = Arc::clone(&last_reply);
        let claim = MacTerminateClaim::with_reply_hook(
            Arc::clone(&shutdown),
            dock_op,
            move |should_terminate| {
                rc.fetch_add(1, Ordering::SeqCst);
                lr.store(should_terminate, Ordering::SeqCst);
            },
        );
        let _ = catch_unwind(AssertUnwindSafe(move || {
            let _held = claim;
            panic!("simulated preflight unwind");
        }));
        assert_eq!(reply_count.load(Ordering::SeqCst), 1);
        assert!(!last_reply.load(Ordering::SeqCst));
        assert_eq!(
            shutdown.lock().unwrap().phase(),
            &ShutdownPhase::Running { active_quit: None }
        );

        // Update Restart active + Dock Quit coalesces (Arm 4), latches
        // macos_terminate_owned, and discharges reply(false) on cancel while
        // dispatch_macos_should_terminate releases both locks before callbacks.
        let update_op = Uuid::new_v4();
        {
            let mut guard = shutdown.lock().unwrap();
            guard
                .try_begin_quit_preflight(&claims, update_op, ShutdownTargetAction::Restart)
                .unwrap();
        }
        let focused = Arc::new(AtomicBool::new(false));
        let f_flag = Arc::clone(&focused);
        let sh_check = Arc::clone(&shutdown);
        let code = dispatch_macos_should_terminate(
            &shutdown,
            &claims,
            Uuid::new_v4(),
            |_| panic!("must coalesce with active update restart"),
            move |_label| {
                // Acquiring shutdown here proves dispatch released both locks
                // before invoking the UI callback.
                assert!(!sh_check.lock().unwrap().is_draining());
                f_flag.store(true, Ordering::SeqCst);
            },
            |_| panic!("must not cancel active update restart"),
        );
        assert_eq!(code, 2);
        assert!(focused.load(Ordering::SeqCst));
        let cancel_count = Arc::new(AtomicUsize::new(0));
        let cc = Arc::clone(&cancel_count);
        let update_claim =
            MacTerminateClaim::with_reply_hook(Arc::clone(&shutdown), update_op, move |proceed| {
                assert!(!proceed);
                cc.fetch_add(1, Ordering::SeqCst);
            });
        update_claim.cancel_now();
        assert_eq!(cancel_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn atomic_quit_commit_refuses_and_stays_running_on_expired_deadline_unarmed_lease_or_new_window(
    ) {
        let claims = Arc::new(WindowClaims::default());
        let mut coord = ShutdownCoordinator::default();
        let op_id = Uuid::new_v4();
        coord
            .try_begin_quit_preflight(&claims, op_id, ShutdownTargetAction::Exit(0))
            .unwrap();
        let _guard = claims
            .claim_single(
                "local::w-1".to_string(),
                WindowClaim {
                    op_id,
                    kind: ClaimKind::Quit,
                    native_incarnation: 1,
                    document_id: Some("doc-local::w-1".to_string()),
                    started_gen: 1,
                    invalidation: ClaimInvalidation::Active,
                },
            )
            .unwrap();
        let now = Instant::now();

        // Expired backstop deadline refuses and stays in Running.
        assert_eq!(
            coord.try_commit_quit_draining(
                &claims,
                op_id,
                &[("local::w-1".to_string(), 1, 1)],
                &["local::w-1".to_string()],
                &[sample_prepared("local::w-1", true)],
                false,
                None,
                Some(now),
                now,
            ),
            Err(QuitCommitRefusal::GateRefused(
                CommitGateRefusal::CommitDeadlineExpired
            ))
        );
        assert!(!coord.is_draining());

        // Expired CLI deadline overrides a generous backstop deadline.
        assert_eq!(
            coord.try_commit_quit_draining(
                &claims,
                op_id,
                &[("local::w-1".to_string(), 1, 1)],
                &["local::w-1".to_string()],
                &[sample_prepared("local::w-1", true)],
                false,
                Some(now),
                Some(now + Duration::from_secs(10)),
                now,
            ),
            Err(QuitCommitRefusal::GateRefused(
                CommitGateRefusal::CommitDeadlineExpired
            ))
        );
        assert!(!coord.is_draining());

        // Missing short_lease_disarmed refuses and stays in Running.
        assert_eq!(
            coord.try_commit_quit_draining(
                &claims,
                op_id,
                &[("local::w-1".to_string(), 1, 1)],
                &["local::w-1".to_string()],
                &[sample_prepared("local::w-1", false)],
                false,
                None,
                Some(now + Duration::from_secs(10)),
                now,
            ),
            Err(QuitCommitRefusal::GateRefused(
                CommitGateRefusal::ShortLeaseNotDisarmed {
                    labels: vec!["local::w-1".to_string()],
                }
            ))
        );
        assert!(!coord.is_draining());

        // New unclaimed eligible window refuses and stays in Running.
        assert_eq!(
            coord.try_commit_quit_draining(
                &claims,
                op_id,
                &[("local::w-1".to_string(), 1, 1)],
                &["local::w-1".to_string(), "local::w-new".to_string()],
                &[sample_prepared("local::w-1", true)],
                false,
                None,
                Some(now + Duration::from_secs(10)),
                now,
            ),
            Err(QuitCommitRefusal::NewEligibleWindow {
                label: "local::w-new".to_string(),
            })
        );
        assert!(!coord.is_draining());

        // Shrink-only inventory (claimed window already closed) succeeds once
        // all gates pass.
        let committed = coord
            .try_commit_quit_draining(
                &claims,
                op_id,
                &[("local::w-1".to_string(), 1, 1)],
                &[],
                &[sample_prepared("local::w-1", true)],
                true,
                None,
                Some(now + Duration::from_secs(10)),
                now,
            )
            .unwrap();
        assert_eq!(committed.final_action, ShutdownTargetAction::Exit(0));
        assert!(committed.keep_promised);
        assert!(coord.is_draining());
    }

    #[test]
    fn connection_admission_fences_stale_connects_across_zero_target_teardown() {
        let admission = Arc::new(ConnectionAdmission::default());

        // Paused direct devserver connect outliving a 0-target forget seal.
        let fence = admission.begin_devserver_connect("ds-1", None).unwrap();
        assert!(admission.is_devserver_fence_current("ds-1", None, fence));
        {
            let seal = admission.seal_entities(vec!["ds-1".to_string()], Vec::new());
            assert!(admission.is_entity_sealed(Some("ds-1"), None));
            assert!(admission.begin_devserver_connect("ds-1", None).is_err());
            admission.invalidate_devserver("ds-1");
            drop(seal);
        }
        assert!(!admission.is_entity_sealed(Some("ds-1"), None));
        assert!(!admission.is_devserver_fence_current("ds-1", None, fence));
        assert!(admission
            .with_devserver_fence_locked("ds-1", None, fence, || true)
            .is_none());
        // Stale connect cannot clear a newer connect's token.
        let newer = admission.begin_devserver_connect("ds-1", None).unwrap();
        assert!(!admission.clear_connecting_if_token("ds-1", fence.token));
        assert!(admission.is_connecting_token_current("ds-1", newer.token));
        assert!(admission.clear_connecting_if_token("ds-1", newer.token));

        // Paused gateway connect outliving a 0-target DisconnectGateway.
        let gw_epoch = admission.begin_gateway_connect("gw-1").unwrap();
        let synth_fence = admission
            .begin_devserver_connect("gw::gw-1::box", Some("gw-1"))
            .unwrap();
        {
            let woken = Arc::new(AtomicBool::new(false));
            let w = Arc::clone(&woken);
            let mut seal = admission
                .seal_entities(Vec::new(), vec!["gw-1".to_string()])
                .with_on_unseal(move || w.store(true, Ordering::SeqCst));
            admission.invalidate_gateway("gw-1", &["gw::gw-1::box".to_string()]);
            seal.suppress_unseal_callback();
            drop(seal);
            assert!(!woken.load(Ordering::SeqCst));
        }
        assert!(!admission.is_gateway_epoch_current("gw-1", gw_epoch));
        assert!(admission
            .with_gateway_epoch_locked("gw-1", gw_epoch, || true)
            .is_none());
        assert!(!admission.is_devserver_fence_current("gw::gw-1::box", Some("gw-1"), synth_fence));
    }

    #[tokio::test(start_paused = true)]
    async fn webview2_flush_tracker_enforces_two_udf_verified_clean_and_keep_latch() {
        let tracker = Arc::new(WebView2FlushTracker::default());
        tracker.note_keep_promised();
        assert!(tracker.effective_keep_promised(false));

        let (ws_gen, _) = tracker.record_process(WebView2Udf::Workspace, 1001);
        let (ln_gen, _) = tracker.record_process(WebView2Udf::Launcher, 2002);

        // Undestroyed windows fail closed and keep latch armed.
        assert_eq!(
            tracker.evaluate_and_update_keep_flag(&["local::w-1".to_string()]),
            TeardownFlushProof::Unverified(UnverifiedFlushReason::UndestroyedWindows(vec![
                "local::w-1".to_string()
            ]))
        );
        assert!(tracker.keep_promised_since_verified_exit());

        // Wrong PID is ignored.
        assert!(!tracker.record_process_exit(WebView2Udf::Workspace, ws_gen, 9999, true));

        // Workspace exits normally while Launcher times out -> Unverified(FlushTimeout)
        // and keep latch stays true.
        assert!(tracker.record_process_exit(WebView2Udf::Workspace, ws_gen, 1001, true));
        assert_eq!(
            tracker.evaluate_and_update_keep_flag(&[]),
            TeardownFlushProof::Unverified(UnverifiedFlushReason::FlushTimeout(vec![(
                WebView2Udf::Launcher,
                2002
            )]))
        );
        assert!(tracker.keep_promised_since_verified_exit());

        // Abnormal launcher exit -> Unverified(AbnormalBrowserExit) and latch stays true.
        assert!(tracker.record_process_exit(WebView2Udf::Launcher, ln_gen, 2002, false));
        assert_eq!(
            tracker.evaluate_and_update_keep_flag(&[]),
            TeardownFlushProof::Unverified(UnverifiedFlushReason::AbnormalBrowserExit(vec![(
                WebView2Udf::Launcher,
                2002
            )]))
        );
        assert!(tracker.keep_promised_since_verified_exit());

        // Clean tracker with both UDFs exiting normally clears the latch.
        let clean = Arc::new(WebView2FlushTracker::default());
        clean.note_keep_promised();
        let (ws2, _) = clean.record_process(WebView2Udf::Workspace, 3001);
        let (ln2, _) = clean.record_process(WebView2Udf::Launcher, 4002);
        let waiter_tracker = Arc::clone(&clean);
        let wait = tokio::spawn(async move {
            waiter_tracker.wait_all_exits(WEBVIEW2_EXIT_TIMEOUT).await;
        });
        tokio::task::yield_now().await;
        assert!(clean.record_process_exit(WebView2Udf::Workspace, ws2, 3001, true));
        assert!(clean.record_process_exit(WebView2Udf::Launcher, ln2, 4002, true));
        wait.await.unwrap();
        assert_eq!(
            clean.evaluate_and_update_keep_flag(&[]),
            TeardownFlushProof::VerifiedClean
        );
        assert!(!clean.keep_promised_since_verified_exit());

        // Registration failure on either UDF fails closed.
        let reg_fail = WebView2FlushTracker::default();
        reg_fail.note_keep_promised();
        reg_fail.mark_registration_failed(WebView2Udf::Launcher);
        assert_eq!(
            reg_fail.evaluate_and_update_keep_flag(&[]),
            TeardownFlushProof::Unverified(UnverifiedFlushReason::RegistrationFailed(vec![
                WebView2Udf::Launcher
            ]))
        );
        assert!(reg_fail.keep_promised_since_verified_exit());
    }

    #[tokio::test(start_paused = true)]
    async fn destroy_barrier_waits_for_all_labels_and_reports_remaining_on_timeout() {
        let hub = DestroyBarrierHub::default();
        let reg = hub.register(["local::w-1".to_string(), "local::w-2".to_string()]);
        hub.mark_destroyed("local::w-1");
        let remaining = reg.wait_all(Duration::from_millis(500)).await;
        assert_eq!(remaining, vec!["local::w-2".to_string()]);

        let barrier = Arc::new(DestroyBarrier::new([
            "local::a".to_string(),
            "local::b".to_string(),
        ]));
        let b2 = Arc::clone(&barrier);
        let waiter = tokio::spawn(async move { b2.wait_all(Duration::from_secs(5)).await });
        tokio::task::yield_now().await;
        barrier.mark_destroyed("local::a");
        barrier.mark_destroyed("local::b");
        assert!(waiter.await.unwrap().is_empty());
    }

    #[test]
    fn unknown_existence_prompt_builders_disable_keep_and_name_unverified_windows() {
        let summary = MultiWindowPromptSummary {
            action_label: "quit Chan".to_string(),
            unconfirmed_window_titles: vec!["Notes".to_string()],
            unverified_window_titles: vec!["Remote Box".to_string(), "Other Box".to_string()],
            copy_failure_reasons: Vec::new(),
            all_copies_stored: true,
            active_transfer_window_titles: Vec::new(),
        };
        assert!(!summary.can_keep_on_device());
        let body = summary.format_body();
        assert!(body.contains(
            "Could not verify whether Remote Box, Other Box have unsaved edits; if those windows hold device copies, those copies could not be removed automatically."
        ));

        let single = format_single_window_unverified_prompt(
            "Notes",
            "page did not respond",
            ActiveTransferKind::None,
        );
        assert_eq!(
            single,
            "Cannot verify whether Notes has unsaved edits (page did not respond). If this window saved a device copy, it could not be removed automatically."
        );
        let single_transfer = format_single_window_unverified_prompt(
            "Notes",
            "page did not respond",
            ActiveTransferKind::Local,
        );
        assert!(single_transfer.contains("active file transfer in progress"));
        assert!(single_transfer.contains("Cannot verify whether Notes has unsaved edits"));
    }

    #[tokio::test]
    async fn waiter_retires_immediately_on_navigation_start_and_rejects_invalid_reports() {
        let registry = ClosePreflightRegistry::default();
        let inc = registry.reserve_incarnation("local::w-1");
        registry
            .register_page("local::w-1", "doc-1".to_string(), 1)
            .unwrap();

        let mut waiter = registry.begin_preflight_waiter(
            "local::w-1",
            inc,
            0,
            Some("doc-1".to_string()),
            ClosePreflightMode::Interactive,
        );
        registry
            .handle_ack("local::w-1", &waiter.request_id, "doc-1")
            .unwrap();
        assert_eq!((&mut waiter.ack_rx).await.unwrap(), Ok("doc-1".to_string()));

        // Invalid interactive report (keep_on_device while !all_copies_stored)
        // aborts the waiter immediately with InvalidReport.
        let invalid = ClosePreflightReport {
            request_id: waiter.request_id.clone(),
            document_id: "doc-1".to_string(),
            phase: "done".to_string(),
            window_title: "Notes".to_string(),
            unconfirmed_count: 1,
            all_copies_stored: false,
            copy_failure_reasons: vec!["quota".to_string()],
            tab_names: vec!["a.md".to_string()],
            tabs: Vec::new(),
            document_edit_revision: 3,
            decision: Some("keep_on_device".to_string()),
        };
        assert!(registry.handle_report("local::w-1", invalid).is_err());
        assert!(matches!(
            (&mut waiter.done_rx).await.unwrap(),
            Err(WaiterAbort::InvalidReport(_))
        ));

        // PageLoadEvent::Started retires an active asking/draining waiter.
        let mut waiter2 = registry.begin_preflight_waiter(
            "local::w-1",
            inc,
            0,
            Some("doc-1".to_string()),
            ClosePreflightMode::Interactive,
        );
        registry.on_page_load_started("local::w-1", inc);
        assert_eq!(
            (&mut waiter2.ack_rx).await.unwrap(),
            Err(WaiterAbort::NavigationChanged)
        );
        assert_eq!(
            (&mut waiter2.done_rx).await.unwrap(),
            Err(WaiterAbort::NavigationChanged)
        );
    }

    #[test]
    fn invalidate_gateway_sweeps_both_synthesized_and_legacy_devserver_prefixes() {
        let admission = ConnectionAdmission::default();
        let gw_id = "gw-abcdef";
        let real_synth = "gw:abcdef:alice:dev-1";
        let legacy_synth = "gw::gw-abcdef::dev-2";
        let unrelated = "gw:999999:bob:dev-3";

        let real_fence = admission
            .begin_devserver_connect(real_synth, Some(gw_id))
            .unwrap();
        let legacy_fence = admission
            .begin_devserver_connect(legacy_synth, Some(gw_id))
            .unwrap();
        let unrelated_fence = admission
            .begin_devserver_connect(unrelated, Some("gw-999999"))
            .unwrap();

        // Sweep with an empty explicit list so prefix matching alone must catch both forms.
        admission.invalidate_gateway(gw_id, &[]);

        assert!(!admission.is_devserver_fence_current(real_synth, Some(gw_id), real_fence));
        assert!(!admission.is_devserver_epoch_current(real_synth, real_fence.epoch));
        assert!(!admission.is_connecting_token_current(real_synth, real_fence.token));

        assert!(!admission.is_devserver_fence_current(legacy_synth, Some(gw_id), legacy_fence));
        assert!(!admission.is_devserver_epoch_current(legacy_synth, legacy_fence.epoch));
        assert!(!admission.is_connecting_token_current(legacy_synth, legacy_fence.token));

        assert!(admission.is_devserver_fence_current(
            unrelated,
            Some("gw-999999"),
            unrelated_fence
        ));
        assert!(admission.is_connecting_token_current(unrelated, unrelated_fence.token));
    }

    #[test]
    fn same_epoch_dual_connect_token_is_rejected_and_atomic_connect_prevents_overlap() {
        let admission = ConnectionAdmission::default();
        let connecting = Mutex::new(HashSet::new());

        let fence_a = admission
            .begin_devserver_connect_atomic("ds-dup", None, &connecting)
            .expect("first connect admitted")
            .expect("first connect gets a fence");
        assert!(connecting.lock().unwrap().contains("ds-dup"));
        assert!(admission.is_devserver_fence_current("ds-dup", None, fence_a));

        // Second concurrent connect on the same devserver is atomically no-opped.
        assert_eq!(
            admission
                .begin_devserver_connect_atomic("ds-dup", None, &connecting)
                .expect("overlap returns Ok(None)"),
            None
        );

        // Even if a second token is minted at the exact same epoch (epoch == 0),
        // `fence_matches` rejects the older token and refuses stale clearing.
        let fence_b = admission
            .begin_devserver_connect("ds-dup", None)
            .expect("second token at same epoch");
        assert_eq!(fence_a.epoch, fence_b.epoch);
        assert_ne!(fence_a.token, fence_b.token);
        assert!(!admission.is_devserver_fence_current("ds-dup", None, fence_a));
        assert!(admission
            .with_devserver_fence_locked("ds-dup", None, fence_a, || true)
            .is_none());
        assert!(!admission.clear_connecting_atomic("ds-dup", fence_a.token, &connecting));
        assert!(connecting.lock().unwrap().contains("ds-dup"));

        assert!(admission.is_devserver_fence_current("ds-dup", None, fence_b));
        assert!(admission.clear_connecting_atomic("ds-dup", fence_b.token, &connecting));
        assert!(!connecting.lock().unwrap().contains("ds-dup"));
        assert!(!admission.is_devserver_fence_current("ds-dup", None, fence_b));
    }

    #[test]
    fn deferred_last_window_exit_retries_once_when_last_non_quit_claim_drains() {
        let claims = Arc::new(WindowClaims::default());
        let drained_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&drained_calls);
        claims.set_on_non_quit_drained(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });

        let mut shutdown = ShutdownCoordinator::default();
        let op_id = Uuid::new_v4();
        let guard = claims
            .claim_single(
                "local::w-last".to_string(),
                WindowClaim {
                    op_id,
                    kind: ClaimKind::SingleHide,
                    native_incarnation: 1,
                    document_id: Some("doc-last".to_string()),
                    started_gen: 1,
                    invalidation: ClaimInvalidation::Active,
                },
            )
            .expect("claim last window");

        // Graceful keep hide holds its claim across native Destroyed until the
        // destroy barrier settles; last-window direct draining must arm the
        // deferred retry atomically under shutdown -> claims.
        assert!(claims.invalidate_for_destroy("local::w-last", Some(1)));
        assert_eq!(
            shutdown.try_begin_last_window_direct_draining(
                &claims,
                ShutdownTargetAction::Exit(0),
                true,
            ),
            Err(QuitStartBlocked::NonQuitClaim {
                holder_label: Some("local::w-last".to_string()),
            })
        );
        assert_eq!(drained_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            shutdown.phase(),
            &ShutdownPhase::Running { active_quit: None }
        );

        // Releasing the last non-quit claim fires the callback exactly once.
        drop(guard);
        assert_eq!(drained_calls.load(Ordering::SeqCst), 1);

        // Subsequent non-quit claim drain without another deferred exit request
        // does not fire again.
        let second = claims
            .claim_single(
                "local::w-other".to_string(),
                WindowClaim {
                    op_id: Uuid::new_v4(),
                    kind: ClaimKind::SingleClose,
                    native_incarnation: 2,
                    document_id: None,
                    started_gen: 0,
                    invalidation: ClaimInvalidation::Active,
                },
            )
            .expect("second claim");
        drop(second);
        assert_eq!(drained_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn shrink_only_quit_claims_allow_destroyed_and_reject_navigated_or_replaced() {
        let claims = Arc::new(WindowClaims::default());
        let op_id = Uuid::new_v4();
        let _guard = claims
            .claim_batch(vec![
                (
                    "local::w-a".to_string(),
                    WindowClaim {
                        op_id,
                        kind: ClaimKind::Quit,
                        native_incarnation: 1,
                        document_id: Some("doc-a".to_string()),
                        started_gen: 1,
                        invalidation: ClaimInvalidation::Active,
                    },
                ),
                (
                    "local::w-b".to_string(),
                    WindowClaim {
                        op_id,
                        kind: ClaimKind::Quit,
                        native_incarnation: 2,
                        document_id: Some("doc-b".to_string()),
                        started_gen: 1,
                        invalidation: ClaimInvalidation::Active,
                    },
                ),
            ])
            .expect("quit batch claim");
        let expected = vec![
            ("local::w-a".to_string(), 1, 1),
            ("local::w-b".to_string(), 2, 1),
        ];

        // Clean destroy of w-b while w-b is absent from live_eligible succeeds.
        assert!(claims.invalidate_for_destroy("local::w-b", Some(2)));
        assert!(claims
            .verify_quit_claims_shrink_only(op_id, &expected, &["local::w-a".to_string()])
            .is_ok());

        // Same-label replacement (w-b appears in live_eligible while claim is Destroyed) fails.
        assert!(claims
            .verify_quit_claims_shrink_only(
                op_id,
                &expected,
                &["local::w-a".to_string(), "local::w-b".to_string()],
            )
            .is_err());

        // Navigation on w-a fails both when live and even if destroyed afterward.
        assert!(claims.invalidate_for_navigation("local::w-a", 1, 2));
        assert!(!claims.invalidate_for_destroy("local::w-a", Some(1)));
        assert!(claims
            .verify_quit_claims_shrink_only(op_id, &expected, &["local::w-a".to_string()])
            .is_err());
        assert!(claims
            .verify_quit_claims_shrink_only(op_id, &expected, &[])
            .is_err());
    }

    #[test]
    fn macos_dispatch_panic_safety_rolls_back_active_quit_without_reply() {
        let claims = Arc::new(WindowClaims::default());
        let shutdown = Arc::new(Mutex::new(ShutdownCoordinator::default()));

        // Panic inside on_start_quit rolls back active_quit to None and returns
        // NSTerminateCancel (0) without sending a spurious AppKit reply.
        let code = dispatch_macos_should_terminate(
            &shutdown,
            &claims,
            Uuid::new_v4(),
            |_op_id| panic!("simulated start-quit panic"),
            |_| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(code, 0);
        assert_eq!(
            shutdown.lock().unwrap().phase(),
            &ShutdownPhase::Running { active_quit: None }
        );

        // Panic inside on_focus_active while coalescing an active quit does not
        // wedge active_quit or lose the pending reply count.
        let active_op = Uuid::new_v4();
        shutdown
            .lock()
            .unwrap()
            .try_begin_quit_preflight(&claims, active_op, ShutdownTargetAction::Exit(0))
            .expect("begin quit preflight");
        let code = dispatch_macos_should_terminate(
            &shutdown,
            &claims,
            Uuid::new_v4(),
            |_| unreachable!(),
            |_label| panic!("simulated focus panic"),
            |_| unreachable!(),
        );
        assert_eq!(code, 2);
        let reply_count = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&reply_count);
        let mac_claim = MacTerminateClaim::with_reply_hook(
            Arc::clone(&shutdown),
            active_op,
            move |should_terminate| {
                assert!(!should_terminate);
                rc.fetch_add(1, Ordering::SeqCst);
            },
        );
        mac_claim.cancel_now();
        assert_eq!(reply_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            shutdown.lock().unwrap().phase(),
            &ShutdownPhase::Running { active_quit: None }
        );

        // Panic inside on_cancel_busy still returns NSTerminateCancel (0).
        let busy_guard = claims
            .claim_single(
                "local::w-busy".to_string(),
                WindowClaim {
                    op_id: Uuid::new_v4(),
                    kind: ClaimKind::SingleClose,
                    native_incarnation: 1,
                    document_id: None,
                    started_gen: 0,
                    invalidation: ClaimInvalidation::Active,
                },
            )
            .expect("busy claim");
        let code = dispatch_macos_should_terminate(
            &shutdown,
            &claims,
            Uuid::new_v4(),
            |_| unreachable!(),
            |_| unreachable!(),
            |_label| panic!("simulated cancel-busy panic"),
        );
        assert_eq!(code, 0);
        assert_eq!(
            shutdown.lock().unwrap().phase(),
            &ShutdownPhase::Running { active_quit: None }
        );
        drop(busy_guard);
    }
}
