//! Coordinated mobile close-preflight wire types, state machines, host-side
//! leave orchestration, native Back confirmation guards, and Android/iOS
//! navigation lifecycle transitions.
//!
//! Host-to-page preflight requests travel as DOM `CustomEvent`s via
//! `window.eval`. Page-to-host replies arrive through the four shared Tauri
//! `invoke` commands validated against `"main"`'s current
//! `(native_incarnation, committed_gen, document_id)` tuple.
//!
//! Lock order across this module is strictly acyclic:
//! - `pending_notices -> navigation_lock -> { close_preflight, pending_show_card }`
//! - `recovery_event_lock -> { navigation_lock -> { close_preflight, pending_show_card }, main_transport_state }`
//! - `active_close_window`, `back_request`, and `remote_origin_versions` are
//!   independent leaf locks.
//!
//! No mutex is held across `.await`, `window.eval`, `window.navigate`,
//! `window.url`, or platform dialog calls.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::Manager;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::state::{
    AppState, BootIpcEvent, BufferedBootIpc, NavigationClaim, NavigationTicket, PageTransportSeed,
    PageTransportState, PageTransportTarget, PendingNavPhase, PendingNavigationTicket,
    PendingRecoveryOp, StagedNavigationMeta,
};

/// Supported close-preflight bridge protocol version.
pub(crate) const CLOSE_PREFLIGHT_PROTOCOL_VERSION: u32 = 1;

/// Default bounded wait for boot support evidence on a remote workspace page.
pub(crate) const BOOT_EVIDENCE_WAIT_DEFAULT: Duration = Duration::from_millis(600);
/// Extended boot-evidence wait when a remote devserver reports an older version
/// hint; expiry still fails closed to unverified rather than bypassing.
pub(crate) const BOOT_EVIDENCE_WAIT_LEGACY_HINT: Duration = Duration::from_millis(1200);

/// Fast ACK budget for a foreground mobile WebView.
pub(crate) const ACK_TIMEOUT_VISIBLE: Duration = Duration::from_millis(350);
/// Extended ACK budget when the mobile WebView is suspended or backgrounded.
pub(crate) const ACK_TIMEOUT_BACKGROUND: Duration = Duration::from_millis(1500);

/// Normal drain budget passed to the SPA during interactive close preflight.
pub(crate) const NORMAL_DRAIN_MS: u64 = 2000;
/// End-to-end wait for a page's drain and recovery-copy report.
pub(crate) const DRAIN_DEADLINE: Duration = Duration::from_millis(3000);

/// Finalize reply budget for a foreground mobile WebView.
pub(crate) const FINALIZE_TIMEOUT_VISIBLE: Duration = Duration::from_millis(1500);
/// Finalize reply budget when the mobile WebView is suspended or backgrounded.
pub(crate) const FINALIZE_TIMEOUT_BACKGROUND: Duration = Duration::from_millis(2500);

/// Host-side short commit lease paired with `PAGE_FREEZE_LEASE_MS` so the page
/// timer always sits at least one second past the host lease deadline.
pub(crate) const HOST_COMMIT_LEASE_MS: u64 = 5000;
/// Page-side short freeze lease used between freeze and discard when discard
/// still follows freeze.
pub(crate) const PAGE_FREEZE_LEASE_MS: u64 = 6000;
/// Commit window after the earliest disarm-short-lease prepare request is sent,
/// leaving headroom under `DEAD_HOST_BACKSTOP_MS` for the 150 s departure bound.
pub(crate) const BACKSTOP_COMMIT_WINDOW_MS: u64 = 15_000;
/// Long safety-net timer on the page after its short lease is disarmed, firing
/// only if the host dies without unloading the page or sending restore.
pub(crate) const DEAD_HOST_BACKSTOP_MS: u64 = 180_000;
/// Minimum remaining lease margin before a discard step requires renewal.
pub(crate) const LEASE_RENEW_HEADROOM_MARGIN_MS: u64 = 500;
/// Maximum re-prompts when `freeze_and_verify` reports newly protected buffers
/// before commit.
pub(crate) const MAX_INVENTORY_RERUNS: usize = 2;
/// Maximum time a dispatched navigation may stay uncommitted before the host
/// stops loading and restores a surviving outgoing page (inside the 180 s
/// page backstop).
#[cfg(any(target_os = "ios", target_os = "android", test))]
pub(crate) const UNCOMMITTED_DEPARTURE_BOUND: Duration = Duration::from_secs(150);

const BACK_CONFIRM_TITLE: &str = "Leave without verifying edits?";

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

// ---------------------------------------------------------------------------
// URL & deadline helpers
// ---------------------------------------------------------------------------

/// Query parameter carrying the unique native dispatch id on launcher loads so
/// delayed Android callbacks from earlier loads of the same launcher URL cannot
/// satisfy a newer departure wait.
pub(crate) const LAUNCHER_DISPATCH_PARAM: &str = "chan_dispatch";

fn attach_launcher_dispatch_marker(url: &mut url::Url, dispatch_id: u64) -> String {
    let marker = dispatch_id.to_string();
    let preserved: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != LAUNCHER_DISPATCH_PARAM)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut query = url.query_pairs_mut();
    query.clear();
    for (k, v) in preserved {
        query.append_pair(&k, &v);
    }
    query.append_pair(LAUNCHER_DISPATCH_PARAM, &marker);
    marker
}

fn launcher_dispatch_marker(url: &url::Url) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == LAUNCHER_DISPATCH_PARAM)
        .map(|(_, v)| v.into_owned())
}

/// Compare two URLs for navigation identity ignoring only the fragment.
///
/// Unlike `crate::same_page`, this preserves query parameters so `?w=` window
/// switches on the same origin never compare equal to the outgoing page.
#[cfg(test)]
pub(crate) fn same_url_ignoring_fragment(left: &url::Url, right: &url::Url) -> bool {
    left.scheme() == right.scheme()
        && left.username() == right.username()
        && left.password() == right.password()
        && left.host() == right.host()
        && left.port() == right.port()
        && left.path() == right.path()
        && left.query() == right.query()
}

/// Compare two URLs ignoring the fragment and transient `t` bearer query
/// parameter while preserving all other query parameters (including `?w=`
/// window ids and unique launcher dispatch markers).
pub(crate) fn same_url_ignoring_token_and_fragment(left: &url::Url, right: &url::Url) -> bool {
    if left.scheme() != right.scheme()
        || left.username() != right.username()
        || left.password() != right.password()
        || left.host() != right.host()
        || left.port() != right.port()
        || left.path() != right.path()
    {
        return false;
    }
    let left_params: Vec<_> = left.query_pairs().filter(|(k, _)| k != "t").collect();
    let right_params: Vec<_> = right.query_pairs().filter(|(k, _)| k != "t").collect();
    left_params == right_params
}

/// Decide whether observing `observed_url` proves that a pending navigation to
/// `target_url` from `committed_url` reverted without committing.
///
/// Returns `false` whenever `target_url` and `committed_url` match ignoring
/// token and fragment (for example, same-URL reload), because an equal URL
/// cannot distinguish a pending reload from a revert.
pub(crate) fn should_infer_url_revert(
    target_url: &url::Url,
    committed_url: &url::Url,
    observed_url: &url::Url,
) -> bool {
    !same_url_ignoring_token_and_fragment(target_url, committed_url)
        && same_url_ignoring_token_and_fragment(observed_url, committed_url)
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

/// Compute the backstop commit deadline from the request that disarms the
/// short lease, including a freeze that finds no targets left to discard.
pub(crate) fn backstop_commit_deadline_from(earliest_disarm_sent: Instant) -> Instant {
    earliest_disarm_sent + Duration::from_millis(BACKSTOP_COMMIT_WINDOW_MS)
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

/// Format the unknown-existence fallback prompt for a single unverified page.
pub(crate) fn format_single_window_unverified_prompt(window_title: &str, reason: &str) -> String {
    format!(
        "Cannot verify whether {window_title} has unsaved edits ({reason}). If this window saved a device copy, it could not be removed automatically."
    )
}

// ---------------------------------------------------------------------------
// Canonical wire types (identical to desktop)
// ---------------------------------------------------------------------------

/// Return value of `close_preflight_register`, shared across desktop and
/// mobile.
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
    /// causes the host to classify the page as unverified rather than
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
    /// Build a `freeze_and_verify` request. Always carries
    /// `dead_host_backstop_ms` so even a discard request whose targets already
    /// synced cleanly can disarm its short lease immediately.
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

    /// Build a `resume` request lifting freeze when no copies were discarded.
    pub(crate) fn resume(operation_id: String, request_id: String, document_id: String) -> Self {
        Self {
            operation_id,
            request_id,
            document_id,
            action: FinalizeAction::Resume,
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

/// Outcome returned by all mobile SPA-initiated leave commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MobileLeaveOutcome {
    Navigated,
    StayedOnPage { reason: String },
}

impl MobileLeaveOutcome {
    /// Construct a `StayedOnPage` outcome with `reason`.
    pub(crate) fn stayed(reason: impl Into<String>) -> Self {
        Self::StayedOnPage {
            reason: reason.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Document support classification & RAII guards
// ---------------------------------------------------------------------------

/// Per-navigation monotonic bridge capability state for `"main"`.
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
}

/// Reason a remote workspace page could not be verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnverifiedReason {
    BootingOrHung,
    ConflictingSupport,
    AckTimeout,
    DrainTimeout,
    EvalError(String),
    InvalidReport(String),
    NavigationChanged,
}

impl UnverifiedReason {
    /// Human-readable short reason suitable for fallback alert text.
    pub(crate) fn description(&self) -> String {
        match self {
            Self::BootingOrHung => "page did not finish registering".to_string(),
            Self::ConflictingSupport => "conflicting bridge state".to_string(),
            Self::AckTimeout => "page did not respond in time".to_string(),
            Self::DrainTimeout => "saving did not finish in time".to_string(),
            Self::EvalError(err) => format!("dispatch failed: {err}"),
            Self::InvalidReport(err) => format!("invalid report: {err}"),
            Self::NavigationChanged => "page reloaded or navigated".to_string(),
        }
    }
}

/// Classification of `"main"`'s current bridge support before dispatching
/// `chan:close-preflight`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SupportClassification {
    /// Non-editable surface or verified older remote SPA.
    Bypass { is_legacy_boot_ipc: bool },
    /// Current bridge-capable document ready for preflight dispatch.
    Current {
        committed_gen: u64,
        native_incarnation: u64,
        document_id: Option<String>,
    },
    /// Page could not be verified and must not be left silently.
    Unverified(UnverifiedReason),
}

/// Tracks an in-flight `request_close_window` departure and post-departure
/// remote discard so WS `window_discarded` echoes coalesce without a second
/// prompt or navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveCloseWindow {
    pub operation_id: String,
    pub committed_gen: u64,
    pub devserver_id: String,
    pub window_id: Option<String>,
    pub dispatch_id: Option<u64>,
}

/// RAII guard clearing `AppState::active_close_window` on early return,
/// cancellation, or unwind when the stored slot still belongs to
/// `operation_id`.
pub(crate) struct ActiveCloseWindowGuard {
    state: Arc<AppState>,
    operation_id: String,
}

impl ActiveCloseWindowGuard {
    /// Install `entry` as the active close-window marker and return a guard
    /// that clears it on drop.
    pub(crate) fn install(state: Arc<AppState>, entry: ActiveCloseWindow) -> Self {
        let operation_id = entry.operation_id.clone();
        *lock_or_recover(&state.active_close_window) = Some(entry);
        Self {
            state,
            operation_id,
        }
    }

    /// Record the dispatched navigation `dispatch_id` on this active close
    /// entry.
    pub(crate) fn set_dispatch_id(&self, dispatch_id: u64) {
        let mut slot = lock_or_recover(&self.state.active_close_window);
        if let Some(active) = slot.as_mut() {
            if active.operation_id == self.operation_id {
                active.dispatch_id = Some(dispatch_id);
            }
        }
    }
}

impl Drop for ActiveCloseWindowGuard {
    fn drop(&mut self) {
        let mut slot = lock_or_recover(&self.state.active_close_window);
        if slot
            .as_ref()
            .is_some_and(|active| active.operation_id == self.operation_id)
        {
            slot.take();
        }
    }
}

/// Report whether an externally forced `window_discarded` / `window_hidden`
/// return for `(committed_gen, window_id)` is already covered by an active
/// `request_close_window` or an already-dispatched departure leaving
/// `committed_gen` toward home.
pub(crate) fn is_forced_return_coalesced(
    state: &AppState,
    committed_gen: u64,
    window_id: Option<&str>,
) -> bool {
    let active_matches = {
        let slot = lock_or_recover(&state.active_close_window);
        slot.as_ref().is_some_and(|active| {
            active.committed_gen == committed_gen
                && match (active.window_id.as_deref(), window_id) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
        })
    };
    if active_matches {
        return true;
    }
    let pending_leaves_home = {
        let nav = lock_or_recover(&state.navigation_lock);
        nav.pending.as_ref().is_some_and(|pending| {
            pending.from_committed_gen == committed_gen
                && is_home_target_url(state, &pending.target_url)
        })
    };
    pending_leaves_home
}

/// Phase of the single-flight native Back / swipe state machine.
pub(crate) enum BackRequestPhase {
    Idle,
    Draining {
        request_id: u64,
        page_generation: u64,
    },
    Prompting {
        request_id: u64,
        page_generation: u64,
        reply_tx: Option<oneshot::Sender<bool>>,
    },
}

/// Leaf-locked single-flight state for native Back / swipe confirmation.
pub(crate) struct BackRequestState {
    next_request_id: u64,
    pub(crate) phase: BackRequestPhase,
}

impl Default for BackRequestState {
    fn default() -> Self {
        Self {
            next_request_id: 0,
            phase: BackRequestPhase::Idle,
        }
    }
}

impl BackRequestState {
    fn next_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.next_request_id
    }
}

/// RAII guard covering BOTH `Draining` and `Prompting` for one exact
/// `(request_id, page_generation)`.
///
/// Disarmed ONLY after `Draining -> Prompting` succeeds AND
/// `platform.show_back_confirm(...)` returns `Ok(())`. Any early return,
/// error, task cancellation, or unwind before disarm resets the matching slot
/// to `Idle` and dismisses a prompting alert outside the lock without ever
/// clearing a newer `(request_id', page_generation')`.
pub(crate) struct BackRequestGuard {
    state: Arc<AppState>,
    request_id: u64,
    page_generation: u64,
    armed: bool,
}

impl BackRequestGuard {
    pub(crate) fn new(state: Arc<AppState>, request_id: u64, page_generation: u64) -> Self {
        Self {
            state,
            request_id,
            page_generation,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BackRequestGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let was_prompting = {
            let mut back = lock_or_recover(&self.state.back_request);
            match &back.phase {
                BackRequestPhase::Draining {
                    request_id,
                    page_generation,
                } if *request_id == self.request_id && *page_generation == self.page_generation => {
                    back.phase = BackRequestPhase::Idle;
                    false
                }
                BackRequestPhase::Prompting {
                    request_id,
                    page_generation,
                    ..
                } if *request_id == self.request_id && *page_generation == self.page_generation => {
                    back.phase = BackRequestPhase::Idle;
                    true
                }
                _ => false,
            }
        };
        if was_prompting {
            if let Ok(platform) = self.state.platform() {
                platform.dismiss_back_confirm(self.request_id);
            }
        }
    }
}

fn reset_back_request_matching(state: &AppState, request_id: u64, page_generation: u64) {
    let mut back = lock_or_recover(&state.back_request);
    let matches = match &back.phase {
        BackRequestPhase::Draining {
            request_id: active_id,
            page_generation: active_gen,
        }
        | BackRequestPhase::Prompting {
            request_id: active_id,
            page_generation: active_gen,
            ..
        } => *active_id == request_id && *active_gen == page_generation,
        BackRequestPhase::Idle => false,
    };
    if matches {
        back.phase = BackRequestPhase::Idle;
    }
}

/// Reset any stale (or all, when `keep_gen` is `None`) Back request to `Idle`,
/// dismissing any active platform alert strictly outside the lock.
pub(crate) fn reset_back_request_if_stale(state: &AppState, keep_gen: Option<u64>) {
    let stale_prompt_id = {
        let mut back = lock_or_recover(&state.back_request);
        match &back.phase {
            BackRequestPhase::Idle => None,
            BackRequestPhase::Draining {
                page_generation, ..
            } => {
                if keep_gen.is_none_or(|g| *page_generation != g) {
                    back.phase = BackRequestPhase::Idle;
                }
                None
            }
            BackRequestPhase::Prompting {
                request_id,
                page_generation,
                ..
            } => {
                if keep_gen.is_none_or(|g| *page_generation != g) {
                    let id = *request_id;
                    back.phase = BackRequestPhase::Idle;
                    Some(id)
                } else {
                    None
                }
            }
        }
    };
    if let Some(request_id) = stale_prompt_id {
        if let Ok(platform) = state.platform() {
            platform.dismiss_back_confirm(request_id);
        }
    }
}

// ---------------------------------------------------------------------------
// Waiter registry & shared Tauri commands
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WaiterAbort {
    NavigationChanged,
    InvalidReport(String),
}

struct PendingReportEntry {
    native_incarnation: u64,
    committed_gen: u64,
    expected_document_id: Option<String>,
    mode: ClosePreflightMode,
    ack_tx: Option<oneshot::Sender<Result<String, WaiterAbort>>>,
    asking_tx: Option<oneshot::Sender<ClosePreflightReport>>,
    done_tx: Option<oneshot::Sender<Result<ClosePreflightReport, WaiterAbort>>>,
}

struct PendingFinalizeEntry {
    native_incarnation: u64,
    committed_gen: u64,
    operation_id: String,
    document_id: String,
    tx: Option<oneshot::Sender<Result<ClosePreflightFinalized, WaiterAbort>>>,
}

/// Finalized freeze/discard operation retained across the gap between
/// `close_preflight_finalized` reply and `stage_pending_navigation_core` so an
/// overtaking forced departure adopts recovery ownership instead of dropping it
/// or letting the superseded caller restore the outgoing page mid-navigation.
struct HandoffRecoveryOp {
    native_incarnation: u64,
    committed_gen: u64,
    operation_id: String,
    request_id: String,
    document_id: String,
}

#[derive(Default)]
struct ClosePreflightInner {
    pending_reports: HashMap<String, PendingReportEntry>,
    pending_finalizes: HashMap<String, PendingFinalizeEntry>,
    handoff_recovery_ops: Vec<HandoffRecoveryOp>,
    timed_out_dispatch_id: Option<u64>,
    #[cfg(test)]
    preflight_tap: Option<tokio::sync::mpsc::UnboundedSender<ClosePreflightEventDetail>>,
    #[cfg(test)]
    finalize_tap: Option<tokio::sync::mpsc::UnboundedSender<ClosePreflightFinalizeDetail>>,
}

/// Leaf-locked waiter table for `"main"`.
///
/// Safe to acquire while holding `AppState::navigation_lock` (`navigation_lock
/// -> close_preflight`); never acquires any other lock internally.
#[derive(Default)]
pub(crate) struct ClosePreflightState {
    inner: Arc<Mutex<ClosePreflightInner>>,
}

pub(crate) struct PreflightWaiterHandle {
    pub(crate) request_id: String,
    pub(crate) ack_rx: oneshot::Receiver<Result<String, WaiterAbort>>,
    pub(crate) asking_rx: oneshot::Receiver<ClosePreflightReport>,
    pub(crate) done_rx: oneshot::Receiver<Result<ClosePreflightReport, WaiterAbort>>,
    inner: Arc<Mutex<ClosePreflightInner>>,
}

impl Drop for PreflightWaiterHandle {
    fn drop(&mut self) {
        lock_or_recover(&self.inner)
            .pending_reports
            .remove(&self.request_id);
    }
}

pub(crate) struct FinalizeWaiterHandle {
    pub(crate) request_id: String,
    pub(crate) rx: oneshot::Receiver<Result<ClosePreflightFinalized, WaiterAbort>>,
    inner: Arc<Mutex<ClosePreflightInner>>,
}

impl Drop for FinalizeWaiterHandle {
    fn drop(&mut self) {
        lock_or_recover(&self.inner)
            .pending_finalizes
            .remove(&self.request_id);
    }
}

impl ClosePreflightState {
    #[cfg(test)]
    pub(crate) fn tap_preflight_events(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<ClosePreflightEventDetail> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        lock_or_recover(&self.inner).preflight_tap = Some(tx);
        rx
    }

    #[cfg(test)]
    pub(crate) fn tap_finalize_events(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<ClosePreflightFinalizeDetail> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        lock_or_recover(&self.inner).finalize_tap = Some(tx);
        rx
    }

    pub(crate) fn mark_dispatch_timed_out(&self, dispatch_id: u64) {
        lock_or_recover(&self.inner).timed_out_dispatch_id = Some(dispatch_id);
    }

    pub(crate) fn take_dispatch_timed_out(&self, dispatch_id: u64) -> bool {
        let mut inner = lock_or_recover(&self.inner);
        if inner.timed_out_dispatch_id == Some(dispatch_id) {
            inner.timed_out_dispatch_id = None;
            true
        } else {
            false
        }
    }

    /// Retire only interactive report waiters (`pending_reports`), leaving
    /// active finalize operations untouched until a navigation stages or
    /// commits.
    pub(crate) fn retire_reports_only(&self) {
        let mut inner = lock_or_recover(&self.inner);
        for (_, mut entry) in inner.pending_reports.drain() {
            if let Some(tx) = entry.ack_tx.take() {
                let _ = tx.send(Err(WaiterAbort::NavigationChanged));
            }
            if let Some(tx) = entry.done_tx.take() {
                let _ = tx.send(Err(WaiterAbort::NavigationChanged));
            }
        }
    }

    /// Retire in-flight finalize waiters belonging to `committed_gen` with
    /// `WaiterAbort::NavigationChanged` and return their
    /// `(operation_id, request_id, document_id)` tuples so an overtaking
    /// navigation adopts recovery ownership if its provisional load fails.
    pub(crate) fn retire_finalizes_for_gen(
        &self,
        committed_gen: u64,
    ) -> Vec<(String, String, String)> {
        let mut inner = lock_or_recover(&self.inner);
        let keys: Vec<String> = inner
            .pending_finalizes
            .iter()
            .filter(|(_, entry)| entry.committed_gen == committed_gen)
            .map(|(req_id, _)| req_id.clone())
            .collect();
        let mut retired = Vec::with_capacity(keys.len());
        for req_id in keys {
            if let Some(mut entry) = inner.pending_finalizes.remove(&req_id) {
                if let Some(tx) = entry.tx.take() {
                    let _ = tx.send(Err(WaiterAbort::NavigationChanged));
                }
                retired.push((entry.operation_id, req_id, entry.document_id));
            }
        }
        retired
    }

    /// Drain finalized recovery operations waiting in the finalize-to-staging
    /// handoff for `(native_incarnation, committed_gen)` so the next staged
    /// navigation adopts recovery ownership atomically under `navigation_lock`.
    pub(crate) fn take_handoff_ops_for_gen(
        &self,
        native_incarnation: u64,
        committed_gen: u64,
    ) -> Vec<(String, String, String)> {
        let mut inner = lock_or_recover(&self.inner);
        let mut taken = Vec::new();
        let mut kept = Vec::with_capacity(inner.handoff_recovery_ops.len());
        for op in inner.handoff_recovery_ops.drain(..) {
            if op.native_incarnation == native_incarnation && op.committed_gen == committed_gen {
                taken.push((op.operation_id, op.request_id, op.document_id));
            } else {
                kept.push(op);
            }
        }
        inner.handoff_recovery_ops = kept;
        taken
    }

    /// Remove a handoff recovery operation once explicitly resumed or restored.
    pub(crate) fn remove_handoff_op(&self, operation_id: &str) {
        lock_or_recover(&self.inner)
            .handoff_recovery_ops
            .retain(|op| op.operation_id != operation_id);
    }

    /// Immediately retire every active report and finalize waiter on proven
    /// replacement or WebView lifecycle teardown so awaiting tasks wake and
    /// exit without waiting out timeouts.
    pub(crate) fn retire_active(&self) {
        let mut inner = lock_or_recover(&self.inner);
        for (_, mut entry) in inner.pending_reports.drain() {
            if let Some(tx) = entry.ack_tx.take() {
                let _ = tx.send(Err(WaiterAbort::NavigationChanged));
            }
            if let Some(tx) = entry.done_tx.take() {
                let _ = tx.send(Err(WaiterAbort::NavigationChanged));
            }
        }
        for (_, mut entry) in inner.pending_finalizes.drain() {
            if let Some(tx) = entry.tx.take() {
                let _ = tx.send(Err(WaiterAbort::NavigationChanged));
            }
        }
        inner.handoff_recovery_ops.clear();
    }

    /// Register a report waiter before dispatching `chan:close-preflight`.
    pub(crate) fn begin_preflight_waiter(
        &self,
        native_incarnation: u64,
        committed_gen: u64,
        expected_document_id: Option<String>,
        mode: ClosePreflightMode,
    ) -> PreflightWaiterHandle {
        let request_id = Uuid::new_v4().to_string();
        let (ack_tx, ack_rx) = oneshot::channel();
        let (asking_tx, asking_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        lock_or_recover(&self.inner).pending_reports.insert(
            request_id.clone(),
            PendingReportEntry {
                native_incarnation,
                committed_gen,
                expected_document_id,
                mode,
                ack_tx: Some(ack_tx),
                asking_tx: Some(asking_tx),
                done_tx: Some(done_tx),
            },
        );
        PreflightWaiterHandle {
            request_id,
            ack_rx,
            asking_rx,
            done_rx,
            inner: Arc::clone(&self.inner),
        }
    }

    /// Register a finalize waiter before dispatching
    /// `chan:close-preflight-finalize`.
    pub(crate) fn begin_finalize_waiter(
        &self,
        native_incarnation: u64,
        committed_gen: u64,
        operation_id: String,
        document_id: String,
    ) -> FinalizeWaiterHandle {
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock_or_recover(&self.inner).pending_finalizes.insert(
            request_id.clone(),
            PendingFinalizeEntry {
                native_incarnation,
                committed_gen,
                operation_id,
                document_id,
                tx: Some(tx),
            },
        );
        FinalizeWaiterHandle {
            request_id,
            rx,
            inner: Arc::clone(&self.inner),
        }
    }
}

fn is_loopback_launcher_url(state: &AppState, url: &url::Url) -> bool {
    crate::mobile_auth::mobile_launcher_url(state).is_ok_and(|home| crate::same_page(url, &home))
}

fn is_home_target_url(state: &AppState, url: &url::Url) -> bool {
    *url == crate::computers_unavailable_url() || is_loopback_launcher_url(state, url)
}

/// Whether `url` is a non-editable mobile surface that never runs workspace
/// close preflight.
pub(crate) fn is_non_editable_mobile_url(state: &AppState, url: &url::Url) -> bool {
    if is_loopback_launcher_url(state, url) {
        return true;
    }
    if matches!(url.scheme(), "about" | "data") {
        return true;
    }
    url.path().ends_with("/connecting.html")
}

fn apply_native_vocabulary_transition(
    current: &DocumentSupport,
    preflight_protocol: Option<u32>,
) -> DocumentSupport {
    match (preflight_protocol, current) {
        (None, DocumentSupport::Unregistered) | (None, DocumentSupport::LegacyBootIpc) => {
            DocumentSupport::LegacyBootIpc
        }
        (None, DocumentSupport::ProtocolDeclared(_))
        | (None, DocumentSupport::Registered { .. })
        | (None, DocumentSupport::ConflictUnverified) => DocumentSupport::ConflictUnverified,
        (Some(ver), DocumentSupport::Unregistered) => DocumentSupport::ProtocolDeclared(ver),
        (Some(ver), DocumentSupport::ProtocolDeclared(prev)) if *prev == ver => {
            DocumentSupport::ProtocolDeclared(ver)
        }
        (
            Some(ver),
            DocumentSupport::Registered {
                document_id,
                protocol_version,
            },
        ) if *protocol_version == ver => DocumentSupport::Registered {
            document_id: document_id.clone(),
            protocol_version: *protocol_version,
        },
        (Some(_), _) => DocumentSupport::ConflictUnverified,
    }
}

fn apply_register_transition(
    current: &DocumentSupport,
    document_id: String,
    protocol_version: u32,
) -> Result<(DocumentSupport, bool), (DocumentSupport, String)> {
    if protocol_version != CLOSE_PREFLIGHT_PROTOCOL_VERSION {
        return Err((
            DocumentSupport::ConflictUnverified,
            format!("unsupported close-preflight protocol version {protocol_version}"),
        ));
    }
    match current {
        DocumentSupport::Unregistered => Ok((
            DocumentSupport::Registered {
                document_id,
                protocol_version,
            },
            true,
        )),
        DocumentSupport::ProtocolDeclared(ver) if *ver == protocol_version => Ok((
            DocumentSupport::Registered {
                document_id,
                protocol_version,
            },
            true,
        )),
        DocumentSupport::Registered {
            document_id: existing,
            protocol_version: existing_ver,
        } if existing == &document_id && *existing_ver == protocol_version => {
            Ok((current.clone(), false))
        }
        DocumentSupport::LegacyBootIpc
        | DocumentSupport::ConflictUnverified
        | DocumentSupport::ProtocolDeclared(_)
        | DocumentSupport::Registered { .. } => Err((
            DocumentSupport::ConflictUnverified,
            "conflicting close-preflight registration for main".to_string(),
        )),
    }
}

/// Record a `native_vocabulary` boot IPC observation on `"main"`.
///
/// Buffers the observation while an Android load is active before commit (for
/// both native-dispatched and organic reloads), ignores it during an
/// uncommitted `Dispatched` navigation so the outgoing document is never
/// tainted, and applies it monotonically to `committed.document_support` on
/// remote pages.
pub(crate) fn record_native_vocabulary(
    state: &AppState,
    preflight_protocol: Option<u32>,
) -> DocumentSupport {
    let (result, notify) = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        if let Some(buf) = nav.android_active_load.as_mut() {
            buf.events
                .push(BootIpcEvent::NativeVocabulary { preflight_protocol });
            return nav.committed.document_support.clone();
        }
        if nav.pending.is_some() {
            return nav.committed.document_support.clone();
        }
        if nav
            .committed
            .url
            .as_ref()
            .is_some_and(|url| is_non_editable_mobile_url(state, url))
        {
            return nav.committed.document_support.clone();
        }
        let next =
            apply_native_vocabulary_transition(&nav.committed.document_support, preflight_protocol);
        let changed = next != nav.committed.document_support;
        nav.committed.document_support = next.clone();
        (
            next,
            changed.then(|| Arc::clone(&nav.committed.support_notify)),
        )
    };
    if let Some(notify) = notify {
        notify.notify_waiters();
    }
    result
}

/// Core implementation of `close_preflight_register`, callable directly from
/// tests and from the Tauri command wrapper.
pub(crate) fn close_preflight_register_impl(
    state: &AppState,
    document_id: String,
    protocol_version: u32,
    recovery_listener_ready: bool,
    acknowledged_replacement_generation: Option<u64>,
) -> Result<PageBridgeRegistration, String> {
    if document_id.trim().is_empty() {
        return Err("close_preflight_register requires a non-empty document_id".to_string());
    }
    let (committed_gen, notify) = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        if let Some(buf) = nav.android_active_load.as_mut() {
            buf.events.push(BootIpcEvent::ClosePreflightRegister {
                document_id,
                protocol_version,
                recovery_listener_ready,
                acknowledged_replacement_generation,
            });
            return Ok(PageBridgeRegistration {
                replacement_generation: 0,
                latest_ready_sequence: None,
            });
        }
        if nav.pending.is_some() {
            return Err("navigation in progress".to_string());
        }
        match apply_register_transition(
            &nav.committed.document_support,
            document_id,
            protocol_version,
        ) {
            Ok((next, changed)) => {
                nav.committed.document_support = next;
                (
                    nav.committed.committed_gen,
                    changed.then(|| Arc::clone(&nav.committed.support_notify)),
                )
            }
            Err((next, err)) => {
                let changed = nav.committed.document_support != next;
                nav.committed.document_support = next;
                let notify = changed.then(|| Arc::clone(&nav.committed.support_notify));
                drop(nav);
                if let Some(notify) = notify {
                    notify.notify_waiters();
                }
                return Err(err);
            }
        }
    };
    if let Some(notify) = notify {
        notify.notify_waiters();
    }
    if !recovery_listener_ready {
        return Ok(PageBridgeRegistration {
            replacement_generation: 0,
            latest_ready_sequence: None,
        });
    }
    Ok(apply_recovery_listener_registration(
        state,
        committed_gen,
        acknowledged_replacement_generation,
    ))
}

fn apply_recovery_listener_registration(
    state: &AppState,
    committed_gen: u64,
    acknowledged_replacement_generation: Option<u64>,
) -> PageBridgeRegistration {
    let _events = lock_or_recover(&state.recovery_event_lock);
    let mut transport = lock_or_recover(&state.main_transport_state);
    let Some(st) = transport.as_mut() else {
        return PageBridgeRegistration {
            replacement_generation: 0,
            latest_ready_sequence: None,
        };
    };
    if st.committed_gen != committed_gen {
        return PageBridgeRegistration {
            replacement_generation: 0,
            latest_ready_sequence: None,
        };
    }
    st.js_listener_ready = true;
    // Only explicit JS consumption ACKs advance acknowledged_generation;
    // initial registration replies remain retryable if the IPC reply drops.
    if let Some(ack_gen) = acknowledged_replacement_generation {
        st.acknowledged_generation = st
            .acknowledged_generation
            .max(ack_gen.min(st.ready_replacement_generation));
    }
    let latest_ready_sequence = st
        .latest_ready_sequence
        .and_then(|(rep_gen, seq)| (rep_gen == st.ready_replacement_generation).then_some(seq));
    PageBridgeRegistration {
        replacement_generation: st.ready_replacement_generation,
        latest_ready_sequence,
    }
}

/// Core implementation of `close_preflight_ack`.
pub(crate) fn close_preflight_ack_impl(
    state: &AppState,
    request_id: &str,
    document_id: &str,
) -> Result<(), String> {
    if document_id.trim().is_empty() {
        return Err("close_preflight_ack requires a non-empty document_id".to_string());
    }
    let nav = lock_or_recover(&state.navigation_lock);
    let win_inc = nav.native_incarnation;
    let win_gen = nav.committed.committed_gen;
    let registered_doc_id = match &nav.committed.document_support {
        DocumentSupport::Registered { document_id, .. } => Some(document_id.as_str()),
        _ => None,
    };
    if let Some(reg_id) = registered_doc_id {
        if reg_id != document_id {
            return Err("close_preflight_ack document_id mismatch for main".to_string());
        }
    }
    let mut inner = lock_or_recover(&state.close_preflight.inner);
    let entry = inner
        .pending_reports
        .get_mut(request_id)
        .ok_or_else(|| format!("no pending close-preflight request {request_id}"))?;
    if entry.native_incarnation != win_inc || entry.committed_gen != win_gen {
        return Err(format!(
            "stale close_preflight_ack for main request {request_id}"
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

/// Core implementation of `close_preflight_report`.
pub(crate) fn close_preflight_report_impl(
    state: &AppState,
    report: ClosePreflightReport,
) -> Result<(), String> {
    let nav = lock_or_recover(&state.navigation_lock);
    let win_inc = nav.native_incarnation;
    let win_gen = nav.committed.committed_gen;
    let registered_doc_id = match &nav.committed.document_support {
        DocumentSupport::Registered { document_id, .. } => Some(document_id.as_str()),
        _ => None,
    };
    if let Some(reg_id) = registered_doc_id {
        if reg_id != report.document_id {
            return Err("close_preflight_report document_id mismatch for main".to_string());
        }
    }
    let mut inner = lock_or_recover(&state.close_preflight.inner);
    let request_id = report.request_id.clone();
    let mode = {
        let entry = inner
            .pending_reports
            .get_mut(&request_id)
            .ok_or_else(|| format!("no pending close-preflight request {request_id}"))?;
        if entry.native_incarnation != win_inc || entry.committed_gen != win_gen {
            return Err(format!(
                "stale close_preflight_report for main request {request_id}"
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

/// Core implementation of `close_preflight_finalized`.
pub(crate) fn close_preflight_finalized_impl(
    state: &AppState,
    reply: ClosePreflightFinalized,
) -> Result<(), String> {
    let nav = lock_or_recover(&state.navigation_lock);
    let win_inc = nav.native_incarnation;
    let win_gen = nav.committed.committed_gen;
    let registered_doc_id = match &nav.committed.document_support {
        DocumentSupport::Registered { document_id, .. } => Some(document_id.as_str()),
        _ => None,
    };
    if let Some(reg_id) = registered_doc_id {
        if reg_id != reply.document_id {
            return Err("close_preflight_finalized document_id mismatch for main".to_string());
        }
    }
    let mut inner = lock_or_recover(&state.close_preflight.inner);
    let request_id = reply.request_id.clone();
    let matches = inner.pending_finalizes.get(&request_id).is_some_and(|e| {
        e.native_incarnation == win_inc
            && e.committed_gen == win_gen
            && e.operation_id == reply.operation_id
            && e.document_id == reply.document_id
    });
    if !matches {
        return Err(format!(
            "stale or unknown close_preflight_finalized for main request {request_id}"
        ));
    }
    if let Some(mut entry) = inner.pending_finalizes.remove(&request_id) {
        if matches!(
            reply.status,
            FinalizeStatus::FrozenOk | FinalizeStatus::DiscardedOk | FinalizeStatus::LeaseRenewed
        ) {
            if let Some(existing) = inner
                .handoff_recovery_ops
                .iter_mut()
                .find(|op| op.operation_id == reply.operation_id)
            {
                existing.native_incarnation = win_inc;
                existing.committed_gen = win_gen;
                existing.request_id = reply.request_id.clone();
                existing.document_id = reply.document_id.clone();
            } else {
                inner.handoff_recovery_ops.push(HandoffRecoveryOp {
                    native_incarnation: win_inc,
                    committed_gen: win_gen,
                    operation_id: reply.operation_id.clone(),
                    request_id: reply.request_id.clone(),
                    document_id: reply.document_id.clone(),
                });
            }
        } else if reply.status == FinalizeStatus::ResumedOk || reply.is_not_frozen_error() {
            inner
                .handoff_recovery_ops
                .retain(|op| op.operation_id != reply.operation_id);
        }
        if let Some(tx) = entry.tx.take() {
            let _ = tx.send(Ok(reply));
        }
    }
    Ok(())
}

/// Register the current document's close-preflight bridge and optionally
/// confirm mobile recovery listener readiness or consumption ACK.
#[tauri::command]
pub fn close_preflight_register<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    document_id: String,
    protocol_version: u32,
    recovery_listener_ready: bool,
    acknowledged_replacement_generation: Option<u64>,
) -> Result<PageBridgeRegistration, String> {
    if window.label() != "main" {
        return Err("close_preflight_register is restricted to main".to_string());
    }
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or_else(|| "mobile state is unavailable".to_string())?;
    close_preflight_register_impl(
        state.inner(),
        document_id,
        protocol_version,
        recovery_listener_ready,
        acknowledged_replacement_generation,
    )
}

/// Acknowledge receipt of a host `chan:close-preflight` request.
#[tauri::command]
pub fn close_preflight_ack<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    request_id: String,
    document_id: String,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("close_preflight_ack is restricted to main".to_string());
    }
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or_else(|| "mobile state is unavailable".to_string())?;
    close_preflight_ack_impl(state.inner(), &request_id, &document_id)
}

/// Deliver a page's `asking` or `done` close-preflight report.
#[tauri::command]
pub fn close_preflight_report<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    report: ClosePreflightReport,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("close_preflight_report is restricted to main".to_string());
    }
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or_else(|| "mobile state is unavailable".to_string())?;
    close_preflight_report_impl(state.inner(), report)
}

/// Deliver a page's `chan:close-preflight-finalize` reply.
#[tauri::command]
pub fn close_preflight_finalized<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    reply: ClosePreflightFinalized,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("close_preflight_finalized is restricted to main".to_string());
    }
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or_else(|| "mobile state is unavailable".to_string())?;
    close_preflight_finalized_impl(state.inner(), reply)
}

// ---------------------------------------------------------------------------
// CustomEvent JS builders & async round-trips
// ---------------------------------------------------------------------------

/// Build the JS statement dispatching `chan:close-preflight`.
pub(crate) fn build_preflight_eval_js(
    detail: &ClosePreflightEventDetail,
) -> Result<String, String> {
    let payload = serde_json::to_string(detail)
        .map_err(|err| format!("serializing close-preflight detail: {err}"))?;
    Ok(format!(
        "window.dispatchEvent(new CustomEvent('chan:close-preflight', {{ detail: {payload} }}));"
    ))
}

/// Build the JS statement dispatching `chan:close-preflight-finalize`.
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
        .map_err(|err| format!("dispatching close-preflight to {}: {err}", window.label()))?;
    #[cfg(test)]
    if let Some(state) = window.app_handle().try_state::<Arc<AppState>>() {
        if let Some(tap) = lock_or_recover(&state.close_preflight.inner)
            .preflight_tap
            .as_ref()
        {
            let _ = tap.send(detail.clone());
        }
    }
    Ok(())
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
    })?;
    #[cfg(test)]
    if let Some(state) = window.app_handle().try_state::<Arc<AppState>>() {
        if let Some(tap) = lock_or_recover(&state.close_preflight.inner)
            .finalize_tap
            .as_ref()
        {
            let _ = tap.send(detail.clone());
        }
    }
    Ok(())
}

/// Dispatch a best-effort `resume` event when no recovery copies were discarded.
pub(crate) fn dispatch_resume_op<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    operation_id: &str,
    document_id: &str,
) {
    let detail = ClosePreflightFinalizeDetail::resume(
        operation_id.to_string(),
        Uuid::new_v4().to_string(),
        document_id.to_string(),
    );
    if let Err(err) = dispatch_finalize_event(window, &detail) {
        tracing::warn!(error = %err, "dispatching mobile resume failed");
    }
}

/// Dispatch a best-effort `resume_and_restore` event so a surviving page clears
/// discard fences, re-stores protected copies, cancels the backstop, and
/// unfreezes.
pub(crate) fn dispatch_resume_and_restore_op<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    operation_id: &str,
    request_id: &str,
    document_id: &str,
) {
    let detail = ClosePreflightFinalizeDetail::resume_and_restore(
        operation_id.to_string(),
        request_id.to_string(),
        document_id.to_string(),
    );
    if let Err(err) = dispatch_finalize_event(window, &detail) {
        tracing::warn!(error = %err, "dispatching mobile resume_and_restore failed");
    }
}

/// Dispatch informational one-way `commit_point` telemetry in the commit UI
/// turn. Correctness never depends on its delivery.
pub(crate) fn dispatch_commit_point_informational<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    prepared: &PreparedMobileCommit,
) {
    let detail = ClosePreflightFinalizeDetail::commit_point(
        prepared.operation_id.clone(),
        Uuid::new_v4().to_string(),
        prepared.document_id.clone(),
    );
    if let Err(err) = dispatch_finalize_event(window, &detail) {
        tracing::debug!(error = %err, "dispatching informational commit_point failed");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
enum WindowReportResult {
    Reported {
        document_id: String,
        report: ClosePreflightReport,
    },
    Unverified(UnverifiedReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FinalizeTransportError {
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

#[allow(clippy::too_many_arguments)]
async fn run_window_report<R: tauri::Runtime>(
    state: &AppState,
    window: &tauri::WebviewWindow<R>,
    native_incarnation: u64,
    committed_gen: u64,
    expected_document_id: Option<String>,
    action: ClosePreflightAction,
    mode: ClosePreflightMode,
    drain_ms: u64,
    active_transfer: ActiveTransferKind,
    ack_timeout: Duration,
    drain_deadline: Duration,
) -> WindowReportResult {
    let mut waiter = state.close_preflight.begin_preflight_waiter(
        native_incarnation,
        committed_gen,
        expected_document_id.clone(),
        mode,
    );
    let detail = ClosePreflightEventDetail {
        request_id: waiter.request_id.clone(),
        document_id: expected_document_id,
        action,
        mode,
        drain_ms,
        active_transfer,
    };
    if let Err(err) = dispatch_preflight_event(window, &detail) {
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
                if asking.is_ok() {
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

async fn run_window_finalize<R: tauri::Runtime>(
    state: &AppState,
    window: &tauri::WebviewWindow<R>,
    native_incarnation: u64,
    committed_gen: u64,
    mut detail: ClosePreflightFinalizeDetail,
    timeout: Duration,
) -> Result<ClosePreflightFinalized, FinalizeTransportError> {
    let mut waiter = state.close_preflight.begin_finalize_waiter(
        native_incarnation,
        committed_gen,
        detail.operation_id.clone(),
        detail.document_id.clone(),
    );
    detail.request_id = waiter.request_id.clone();
    if let Err(err) = dispatch_finalize_event(window, &detail) {
        return Err(FinalizeTransportError::EvalError(err));
    }
    match tokio::time::timeout(timeout, &mut waiter.rx).await {
        Ok(Ok(Ok(reply))) => Ok(reply),
        Ok(Ok(Err(_))) | Ok(Err(_)) => Err(FinalizeTransportError::NavigationChanged),
        Err(_) => Err(FinalizeTransportError::Timeout),
    }
}

// ---------------------------------------------------------------------------
// Support classification & boot-evidence wait
// ---------------------------------------------------------------------------

fn classify_mobile_support_sync(
    state: &AppState,
    url: Option<&url::Url>,
    committed_gen: u64,
    native_incarnation: u64,
    support: &DocumentSupport,
    bypass_unminted: bool,
) -> SupportClassification {
    if let Some(url) = url {
        if is_non_editable_mobile_url(state, url) {
            return SupportClassification::Bypass {
                is_legacy_boot_ipc: false,
            };
        }
    } else {
        return SupportClassification::Bypass {
            is_legacy_boot_ipc: false,
        };
    }

    match support {
        DocumentSupport::Registered { document_id, .. } => SupportClassification::Current {
            committed_gen,
            native_incarnation,
            document_id: Some(document_id.clone()),
        },
        DocumentSupport::ProtocolDeclared(_) => SupportClassification::Current {
            committed_gen,
            native_incarnation,
            document_id: None,
        },
        DocumentSupport::LegacyBootIpc => SupportClassification::Bypass {
            is_legacy_boot_ipc: true,
        },
        DocumentSupport::ConflictUnverified => {
            SupportClassification::Unverified(UnverifiedReason::ConflictingSupport)
        }
        DocumentSupport::Unregistered => {
            if bypass_unminted {
                let minted = url
                    .and_then(crate::navigation::http_origin)
                    .is_some_and(|origin| crate::runtime_capability::is_minted_origin(&origin));
                if !minted {
                    return SupportClassification::Bypass {
                        is_legacy_boot_ipc: false,
                    };
                }
            }
            SupportClassification::Unverified(UnverifiedReason::BootingOrHung)
        }
    }
}

/// Wait up to `BOOT_EVIDENCE_WAIT` (`600 ms` default, `1200 ms` when the
/// remote devserver's version hint is `< 0.140`) for boot IPC on an
/// `Unregistered` remote page. Always fails closed to `Unverified` on timeout.
pub(crate) async fn await_mobile_boot_evidence(
    state: &AppState,
    expected_gen: u64,
    bypass_unminted: bool,
) -> SupportClassification {
    let version_hint = {
        let nav = lock_or_recover(&state.navigation_lock);
        nav.committed
            .url
            .as_ref()
            .and_then(crate::navigation::http_origin)
            .and_then(|origin| state.remote_origin_version(&origin))
    };
    let wait_budget = if is_older_than_0_140(version_hint.as_deref()) == Some(true) {
        BOOT_EVIDENCE_WAIT_LEGACY_HINT
    } else {
        BOOT_EVIDENCE_WAIT_DEFAULT
    };
    let tokio_deadline = tokio::time::Instant::now() + wait_budget;

    loop {
        let (committed_gen, native_incarnation, url, support, notify) = {
            let nav = lock_or_recover(&state.navigation_lock);
            (
                nav.committed.committed_gen,
                nav.native_incarnation,
                nav.committed.url.clone(),
                nav.committed.document_support.clone(),
                Arc::clone(&nav.committed.support_notify),
            )
        };
        if committed_gen != expected_gen {
            return SupportClassification::Unverified(UnverifiedReason::NavigationChanged);
        }
        let classified = classify_mobile_support_sync(
            state,
            url.as_ref(),
            committed_gen,
            native_incarnation,
            &support,
            bypass_unminted,
        );
        if support != DocumentSupport::Unregistered
            || !matches!(
                classified,
                SupportClassification::Unverified(UnverifiedReason::BootingOrHung)
            )
        {
            return classified;
        }

        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        {
            let nav = lock_or_recover(&state.navigation_lock);
            if nav.committed.committed_gen != expected_gen {
                return SupportClassification::Unverified(UnverifiedReason::NavigationChanged);
            }
            if nav.committed.document_support != DocumentSupport::Unregistered {
                return classify_mobile_support_sync(
                    state,
                    nav.committed.url.as_ref(),
                    nav.committed.committed_gen,
                    nav.native_incarnation,
                    &nav.committed.document_support,
                    bypass_unminted,
                );
            }
        }

        if tokio::time::timeout_at(tokio_deadline, notified)
            .await
            .is_err()
        {
            let nav = lock_or_recover(&state.navigation_lock);
            if nav.committed.committed_gen != expected_gen {
                return SupportClassification::Unverified(UnverifiedReason::NavigationChanged);
            }
            return classify_mobile_support_sync(
                state,
                nav.committed.url.as_ref(),
                nav.committed.committed_gen,
                nav.native_incarnation,
                &nav.committed.document_support,
                bypass_unminted,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Host-orchestrated mobile leave preflight & commit-prepare engine
// ---------------------------------------------------------------------------

/// Approved interactive preflight snapshot carried across unfrozen slow prep
/// into `run_mobile_commit_prepare`.
#[derive(Debug, Clone)]
pub(crate) struct ApprovedMobilePreflight {
    pub committed_gen: u64,
    pub native_incarnation: u64,
    pub document_id: String,
    pub decision: ClosePreflightDecision,
    pub report: ClosePreflightReport,
    pub action: ClosePreflightAction,
    pub drain_ms: u64,
}

/// Result of interactive mobile leave preflight (before slow prep).
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum MobilePreflightDecision {
    /// Non-editable surface or verified `LegacyBootIpc` page: skip commit
    /// prepare.
    Bypass { is_legacy_boot_ipc: bool },
    /// User chose "Keep editing" or declined leaving.
    Cancel { reason: String },
    /// Current page verified and approved leaving; pass to
    /// `run_mobile_commit_prepare` after slow prep.
    Proceed(ApprovedMobilePreflight),
    /// Page could not be verified and the user confirmed leaving through the
    /// native two-button fallback alert.
    ProceedUnverified,
}

/// Prepared commit proof returned by `run_mobile_commit_prepare` and verified
/// before crossing the UI-thread departure gate.
#[derive(Debug, Clone)]
pub(crate) struct PreparedMobileCommit {
    pub operation_id: String,
    pub request_id: String,
    pub document_id: String,
    pub committed_gen: u64,
    pub native_incarnation: u64,
    pub short_lease_disarmed: bool,
    pub status: FinalizeStatus,
    pub backstop_commit_deadline: Instant,
    #[cfg(test)]
    pub verified_targets: Vec<VerifiedTarget>,
}

impl PreparedMobileCommit {
    /// Bind this prepared commit proof to a dispatched navigation so
    /// post-commit failure can dispatch `resume_and_restore`.
    pub(crate) fn into_recovery_op(self, dispatch_id: u64) -> PendingRecoveryOp {
        PendingRecoveryOp {
            dispatch_id,
            from_committed_gen: self.committed_gen,
            operation_id: self.operation_id,
            request_id: self.request_id,
            document_id: self.document_id,
        }
    }
}

/// Outcome of `run_mobile_commit_prepare`.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum MobileCommitPrepareOutcome {
    /// Page is frozen/fenced with `short_lease_disarmed == true` and ready for
    /// atomic UI-thread commit before `backstop_commit_deadline`.
    Ready(PreparedMobileCommit),
    /// Prepare was vetoed, cancelled on re-prompt, or failed; any frozen or
    /// fenced page has already been sent `resume_and_restore`.
    Aborted { reason: String },
}

/// Interpreted result of a single `freeze_and_verify` or `commit_discard`
/// reply.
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

/// Verify pre-gate invariants on a prepared mobile commit before dispatching
/// navigation. Refuses commit unless `short_lease_disarmed == true`, status is
/// `FrozenOk | DiscardedOk`, and `now < backstop_commit_deadline`.
pub(crate) fn verify_mobile_commit_gate(
    prepared: &PreparedMobileCommit,
    now: Instant,
) -> Result<(), &'static str> {
    if !matches!(
        prepared.status,
        FinalizeStatus::FrozenOk | FinalizeStatus::DiscardedOk
    ) {
        return Err("unexpected_finalize_status");
    }
    if !prepared.short_lease_disarmed {
        return Err("short_lease_not_disarmed");
    }
    if now >= prepared.backstop_commit_deadline {
        return Err("commit_deadline_expired");
    }
    Ok(())
}

fn mobile_ack_timeout(state: &AppState) -> Duration {
    if state.mobile_suspended.load(Ordering::Acquire) {
        ACK_TIMEOUT_BACKGROUND
    } else {
        ACK_TIMEOUT_VISIBLE
    }
}

fn mobile_finalize_timeout(state: &AppState) -> Duration {
    if state.mobile_suspended.load(Ordering::Acquire) {
        FINALIZE_TIMEOUT_BACKGROUND
    } else {
        FINALIZE_TIMEOUT_VISIBLE
    }
}

fn page_label_for_unverified(state: &AppState) -> String {
    state
        .committed_url()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "this page".to_string())
}

async fn prompt_unverified_from_draining(
    state: &Arc<AppState>,
    request_id: u64,
    page_generation: u64,
    guard: &mut BackRequestGuard,
    reason: &UnverifiedReason,
) -> bool {
    let title = BACK_CONFIRM_TITLE;
    let window_title = page_label_for_unverified(state);
    let message = format_single_window_unverified_prompt(&window_title, &reason.description());

    if state.committed_gen() != page_generation {
        return false;
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    {
        let mut back = lock_or_recover(&state.back_request);
        match &back.phase {
            BackRequestPhase::Draining {
                request_id: active_id,
                page_generation: active_gen,
            } if *active_id == request_id && *active_gen == page_generation => {
                back.phase = BackRequestPhase::Prompting {
                    request_id,
                    page_generation,
                    reply_tx: Some(reply_tx),
                };
            }
            _ => return false,
        }
    }

    let show_result = state
        .platform()
        .and_then(|platform| platform.show_back_confirm(request_id, title, &message));
    match show_result {
        Ok(()) => {
            guard.disarm();
        }
        Err(error) => {
            // Synchronously reset Prompting -> Idle before returning so a
            // subsequent Back press never sees a wedged prompt state.
            reset_back_request_matching(state, request_id, page_generation);
            guard.disarm();
            tracing::warn!(request_id, %error, "presenting native back confirmation failed");
            return false;
        }
    }

    match reply_rx.await {
        Ok(true) => state.committed_gen() == page_generation,
        Ok(false) | Err(_) => false,
    }
}

async fn prompt_unverified_standalone(
    state: &Arc<AppState>,
    page_generation: u64,
    reason: &UnverifiedReason,
) -> bool {
    let (request_id, stale_prompt_id) = {
        let mut back = lock_or_recover(&state.back_request);
        let stale = match &back.phase {
            BackRequestPhase::Draining {
                page_generation: active_gen,
                ..
            }
            | BackRequestPhase::Prompting {
                page_generation: active_gen,
                ..
            } if *active_gen == page_generation => return false,
            BackRequestPhase::Prompting { request_id, .. } => Some(*request_id),
            BackRequestPhase::Draining { .. } | BackRequestPhase::Idle => None,
        };
        let req_id = back.next_id();
        back.phase = BackRequestPhase::Draining {
            request_id: req_id,
            page_generation,
        };
        (req_id, stale)
    };
    if let Some(stale_id) = stale_prompt_id {
        if let Ok(platform) = state.platform() {
            platform.dismiss_back_confirm(stale_id);
        }
    }
    let mut guard = BackRequestGuard::new(Arc::clone(state), request_id, page_generation);
    prompt_unverified_from_draining(state, request_id, page_generation, &mut guard, reason).await
}

/// Run host-orchestrated interactive mobile leave preflight (page stays
/// unfrozen).
///
/// Handles `BOOT_EVIDENCE_WAIT` (`600 ms` / `1200 ms`, failing closed on
/// timeout), `chan:close-preflight` (`drain_ms`, `ACK_TIMEOUT_*`,
/// `DRAIN_DEADLINE` paused on `asking`), and native two-button unknown-existence
/// fallback when `confirm_on_unverified` is true. Rejects immediately with
/// `Cancel { reason: "navigation_changed" }` if `committed_gen` no longer
/// matches `expected_gen`.
pub(crate) async fn run_mobile_leave_preflight<R: tauri::Runtime>(
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
    expected_gen: u64,
    action: ClosePreflightAction,
    drain_ms: u64,
    active_transfer: ActiveTransferKind,
    confirm_on_unverified: bool,
) -> MobilePreflightDecision {
    if state.committed_gen() != expected_gen {
        return MobilePreflightDecision::Cancel {
            reason: "navigation_changed".to_string(),
        };
    }
    let classification = await_mobile_boot_evidence(state, expected_gen, true).await;
    match classification {
        SupportClassification::Bypass { is_legacy_boot_ipc } => {
            MobilePreflightDecision::Bypass { is_legacy_boot_ipc }
        }
        SupportClassification::Unverified(reason) => {
            if matches!(reason, UnverifiedReason::NavigationChanged) {
                return MobilePreflightDecision::Cancel {
                    reason: "navigation_changed".to_string(),
                };
            }
            if !confirm_on_unverified {
                return MobilePreflightDecision::Cancel {
                    reason: format!("unverified: {}", reason.description()),
                };
            }
            if prompt_unverified_standalone(state, expected_gen, &reason).await {
                MobilePreflightDecision::ProceedUnverified
            } else {
                MobilePreflightDecision::Cancel {
                    reason: "user_cancelled".to_string(),
                }
            }
        }
        SupportClassification::Current {
            committed_gen,
            native_incarnation,
            document_id,
        } => {
            let ack_timeout = mobile_ack_timeout(state);
            match run_window_report(
                state,
                window,
                native_incarnation,
                committed_gen,
                document_id,
                action,
                ClosePreflightMode::Interactive,
                drain_ms,
                active_transfer,
                ack_timeout,
                DRAIN_DEADLINE,
            )
            .await
            {
                WindowReportResult::Reported {
                    document_id,
                    report,
                } => match report.parsed_decision() {
                    Some(ClosePreflightDecision::Cancel) => MobilePreflightDecision::Cancel {
                        reason: "user_cancelled".to_string(),
                    },
                    Some(
                        decision @ (ClosePreflightDecision::Clean
                        | ClosePreflightDecision::KeepOnDevice
                        | ClosePreflightDecision::Discard),
                    ) => MobilePreflightDecision::Proceed(ApprovedMobilePreflight {
                        committed_gen,
                        native_incarnation,
                        document_id,
                        decision,
                        report,
                        action,
                        drain_ms,
                    }),
                    None => MobilePreflightDecision::Cancel {
                        reason: "invalid_decision".to_string(),
                    },
                },
                WindowReportResult::Unverified(reason) => {
                    if matches!(reason, UnverifiedReason::NavigationChanged) {
                        return MobilePreflightDecision::Cancel {
                            reason: "navigation_changed".to_string(),
                        };
                    }
                    if !confirm_on_unverified {
                        return MobilePreflightDecision::Cancel {
                            reason: format!("unverified: {}", reason.description()),
                        };
                    }
                    if prompt_unverified_standalone(state, committed_gen, &reason).await {
                        MobilePreflightDecision::ProceedUnverified
                    } else {
                        MobilePreflightDecision::Cancel {
                            reason: "user_cancelled".to_string(),
                        }
                    }
                }
            }
        }
    }
}

/// Dispatch `resume_and_restore` for `operation_id` if `(native_incarnation,
/// committed_gen)` is still the committed document and no pending navigation
/// has already adopted recovery ownership for `operation_id`.
pub(crate) fn restore_operation_if_same_document_unowned<R: tauri::Runtime>(
    state: &AppState,
    window: &tauri::WebviewWindow<R>,
    native_incarnation: u64,
    committed_gen: u64,
    operation_id: &str,
    document_id: &str,
) {
    let should_restore = {
        let nav = lock_or_recover(&state.navigation_lock);
        // Strict lock order: `navigation_lock -> close_preflight`.
        state.close_preflight.remove_handoff_op(operation_id);
        if nav.committed.committed_gen != committed_gen
            || nav.native_incarnation != native_incarnation
        {
            false
        } else {
            let owned_by_pending = nav.pending.as_ref().is_some_and(|pending| {
                pending.recovery_ops.iter().any(|op| {
                    op.operation_id == operation_id && op.from_committed_gen == committed_gen
                })
            });
            !owned_by_pending
        }
    };
    if should_restore {
        dispatch_resume_and_restore_op(
            window,
            operation_id,
            &Uuid::new_v4().to_string(),
            document_id,
        );
    }
}

/// Dispatch `resume_and_restore` for `operation_id` if `approved`'s document
/// is still committed and no pending navigation already adopted recovery
/// ownership for `operation_id`.
fn restore_if_same_document_unowned<R: tauri::Runtime>(
    state: &AppState,
    window: &tauri::WebviewWindow<R>,
    approved: &ApprovedMobilePreflight,
    operation_id: &str,
) {
    restore_operation_if_same_document_unowned(
        state,
        window,
        approved.native_incarnation,
        approved.committed_gen,
        operation_id,
        &approved.document_id,
    );
}

/// Run short commit prepare (`freeze_and_verify` + optional `renew_lease` /
/// `commit_discard`), proving `short_lease_disarmed == true` and
/// `Instant::now() < backstop_commit_deadline` before returning `Ready`.
///
/// On any refusal, veto, timeout, or missing disarm proof once
/// `freeze_and_verify` has been dispatched, dispatches `resume_and_restore`
/// to the surviving document unless a pending navigation already adopted
/// recovery ownership (skipping only `not_frozen` on `freeze_and_verify` and
/// `NewlyProtected` retries that send `resume`).
pub(crate) async fn run_mobile_commit_prepare<R: tauri::Runtime>(
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
    mut approved: ApprovedMobilePreflight,
    active_transfer: ActiveTransferKind,
) -> MobileCommitPrepareOutcome {
    let mut reruns: usize = 0;

    loop {
        if state.committed_gen() != approved.committed_gen
            || state.native_incarnation() != approved.native_incarnation
        {
            return MobileCommitPrepareOutcome::Aborted {
                reason: "navigation_changed".to_string(),
            };
        }

        let intent = match approved.decision {
            ClosePreflightDecision::Discard => FinalizeIntent::Discard,
            ClosePreflightDecision::KeepOnDevice | ClosePreflightDecision::Clean => {
                FinalizeIntent::KeepOnDevice
            }
            ClosePreflightDecision::Cancel => {
                return MobileCommitPrepareOutcome::Aborted {
                    reason: "user_cancelled".to_string(),
                };
            }
        };
        let disarm_short_lease = intent == FinalizeIntent::KeepOnDevice;
        let operation_id = Uuid::new_v4().to_string();
        let finalize_timeout = mobile_finalize_timeout(state);

        let freeze_sent_at = Instant::now();
        let mut host_commit_deadline = freeze_sent_at + Duration::from_millis(HOST_COMMIT_LEASE_MS);

        let freeze_detail = ClosePreflightFinalizeDetail::freeze_and_verify(
            operation_id.clone(),
            String::new(),
            approved.report.request_id.clone(),
            approved.document_id.clone(),
            intent,
            disarm_short_lease,
            approved.report.document_edit_revision,
            approved.report.expected_protected_tab_lifetime_ids(),
            approved.report.target_tokens(),
        );

        let freeze_reply = match run_window_finalize(
            state,
            window,
            approved.native_incarnation,
            approved.committed_gen,
            freeze_detail,
            finalize_timeout,
        )
        .await
        {
            Ok(reply) => reply,
            Err(FinalizeTransportError::Timeout) => {
                restore_if_same_document_unowned(state, window, &approved, &operation_id);
                return MobileCommitPrepareOutcome::Aborted {
                    reason: "finalize_timeout".to_string(),
                };
            }
            Err(FinalizeTransportError::NavigationChanged) => {
                restore_if_same_document_unowned(state, window, &approved, &operation_id);
                return MobileCommitPrepareOutcome::Aborted {
                    reason: "navigation_changed".to_string(),
                };
            }
            Err(FinalizeTransportError::EvalError(err)) => {
                restore_if_same_document_unowned(state, window, &approved, &operation_id);
                return MobileCommitPrepareOutcome::Aborted {
                    reason: format!("eval_error: {err}"),
                };
            }
        };

        let freeze_request_id = freeze_reply.request_id.clone();
        match classify_prepare_reply(intent, disarm_short_lease, freeze_reply) {
            PrepareStepOutcome::NewlyProtected { .. } => {
                if reruns >= MAX_INVENTORY_RERUNS {
                    restore_if_same_document_unowned(state, window, &approved, &operation_id);
                    return MobileCommitPrepareOutcome::Aborted {
                        reason: "newly_protected_limit".to_string(),
                    };
                }
                state.close_preflight.remove_handoff_op(&operation_id);
                dispatch_resume_op(window, &operation_id, &approved.document_id);
                reruns += 1;
                let ack_timeout = mobile_ack_timeout(state);
                match run_window_report(
                    state,
                    window,
                    approved.native_incarnation,
                    approved.committed_gen,
                    Some(approved.document_id.clone()),
                    approved.action,
                    ClosePreflightMode::Interactive,
                    approved.drain_ms,
                    active_transfer,
                    ack_timeout,
                    DRAIN_DEADLINE,
                )
                .await
                {
                    WindowReportResult::Reported {
                        document_id,
                        report,
                    } => match report.parsed_decision() {
                        Some(ClosePreflightDecision::Cancel) => {
                            return MobileCommitPrepareOutcome::Aborted {
                                reason: "user_cancelled".to_string(),
                            };
                        }
                        Some(decision) => {
                            approved.document_id = document_id;
                            approved.decision = decision;
                            approved.report = report;
                            continue;
                        }
                        None => {
                            return MobileCommitPrepareOutcome::Aborted {
                                reason: "invalid_decision".to_string(),
                            };
                        }
                    },
                    WindowReportResult::Unverified(reason) => {
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: format!("unverified: {}", reason.description()),
                        };
                    }
                }
            }
            PrepareStepOutcome::Stale { .. } => {
                restore_if_same_document_unowned(state, window, &approved, &operation_id);
                return MobileCommitPrepareOutcome::Aborted {
                    reason: "stale".to_string(),
                };
            }
            PrepareStepOutcome::CopyUnavailable { .. } => {
                restore_if_same_document_unowned(state, window, &approved, &operation_id);
                return MobileCommitPrepareOutcome::Aborted {
                    reason: "copy_unavailable".to_string(),
                };
            }
            PrepareStepOutcome::RemoveFailed { .. } => {
                restore_if_same_document_unowned(state, window, &approved, &operation_id);
                return MobileCommitPrepareOutcome::Aborted {
                    reason: "remove_failed".to_string(),
                };
            }
            PrepareStepOutcome::Error { not_frozen, .. } => {
                if !not_frozen {
                    restore_if_same_document_unowned(state, window, &approved, &operation_id);
                }
                return MobileCommitPrepareOutcome::Aborted {
                    reason: if not_frozen {
                        "not_frozen".to_string()
                    } else {
                        "finalize_error".to_string()
                    },
                };
            }
            PrepareStepOutcome::Discarded { .. } => {
                restore_if_same_document_unowned(state, window, &approved, &operation_id);
                return MobileCommitPrepareOutcome::Aborted {
                    reason: "unexpected_discard_reply".to_string(),
                };
            }
            PrepareStepOutcome::Frozen {
                short_lease_disarmed,
                verified_targets,
                skip_discard_step,
            } => {
                if intent == FinalizeIntent::KeepOnDevice || skip_discard_step {
                    let backstop_commit_deadline = backstop_commit_deadline_from(freeze_sent_at);
                    let prepared = PreparedMobileCommit {
                        operation_id: operation_id.clone(),
                        request_id: freeze_request_id,
                        document_id: approved.document_id.clone(),
                        committed_gen: approved.committed_gen,
                        native_incarnation: approved.native_incarnation,
                        short_lease_disarmed,
                        status: FinalizeStatus::FrozenOk,
                        backstop_commit_deadline,
                        #[cfg(test)]
                        verified_targets,
                    };
                    #[cfg(not(test))]
                    let _ = verified_targets;
                    if let Err(reason) = verify_mobile_commit_gate(&prepared, Instant::now()) {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: reason.to_string(),
                        };
                    }
                    return MobileCommitPrepareOutcome::Ready(prepared);
                }

                // Discard path: renew the 6 s short lease if headroom before
                // `commit_discard` is tighter than `finalize_timeout + 500 ms`.
                if needs_lease_renewal(host_commit_deadline, finalize_timeout, Instant::now()) {
                    let renew_sent_at = Instant::now();
                    let renew_detail = ClosePreflightFinalizeDetail::renew_lease(
                        operation_id.clone(),
                        String::new(),
                        approved.document_id.clone(),
                    );
                    match run_window_finalize(
                        state,
                        window,
                        approved.native_incarnation,
                        approved.committed_gen,
                        renew_detail,
                        finalize_timeout,
                    )
                    .await
                    {
                        Ok(reply) if reply.status == FinalizeStatus::LeaseRenewed => {
                            host_commit_deadline =
                                renew_sent_at + Duration::from_millis(HOST_COMMIT_LEASE_MS);
                        }
                        Ok(reply) => {
                            restore_if_same_document_unowned(
                                state,
                                window,
                                &approved,
                                &operation_id,
                            );
                            return MobileCommitPrepareOutcome::Aborted {
                                reason: if reply.is_not_frozen_error() {
                                    "not_frozen".to_string()
                                } else {
                                    "lease_renew_failed".to_string()
                                },
                            };
                        }
                        Err(FinalizeTransportError::NavigationChanged) => {
                            restore_if_same_document_unowned(
                                state,
                                window,
                                &approved,
                                &operation_id,
                            );
                            return MobileCommitPrepareOutcome::Aborted {
                                reason: "navigation_changed".to_string(),
                            };
                        }
                        Err(_) => {
                            restore_if_same_document_unowned(
                                state,
                                window,
                                &approved,
                                &operation_id,
                            );
                            return MobileCommitPrepareOutcome::Aborted {
                                reason: "lease_renew_timeout".to_string(),
                            };
                        }
                    }
                }

                let discard_detail = ClosePreflightFinalizeDetail::commit_discard(
                    operation_id.clone(),
                    String::new(),
                    approved.document_id.clone(),
                    approved.report.document_edit_revision,
                    verified_targets,
                );
                let discard_sent_at = Instant::now();
                if discard_sent_at >= host_commit_deadline {
                    restore_if_same_document_unowned(state, window, &approved, &operation_id);
                    return MobileCommitPrepareOutcome::Aborted {
                        reason: "commit_deadline_expired".to_string(),
                    };
                }

                let backstop_commit_deadline = backstop_commit_deadline_from(discard_sent_at);
                let discard_reply = match run_window_finalize(
                    state,
                    window,
                    approved.native_incarnation,
                    approved.committed_gen,
                    discard_detail,
                    finalize_timeout,
                )
                .await
                {
                    Ok(reply) => reply,
                    Err(FinalizeTransportError::NavigationChanged) => {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: "navigation_changed".to_string(),
                        };
                    }
                    Err(FinalizeTransportError::EvalError(err)) => {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: format!("eval_error: {err}"),
                        };
                    }
                    Err(FinalizeTransportError::Timeout) => {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: "discard_timeout".to_string(),
                        };
                    }
                };
                let discard_request_id = discard_reply.request_id.clone();
                match classify_discard_reply(discard_reply) {
                    PrepareStepOutcome::Discarded {
                        short_lease_disarmed,
                        verified_targets,
                    } => {
                        let prepared = PreparedMobileCommit {
                            operation_id: operation_id.clone(),
                            request_id: discard_request_id,
                            document_id: approved.document_id.clone(),
                            committed_gen: approved.committed_gen,
                            native_incarnation: approved.native_incarnation,
                            short_lease_disarmed,
                            status: FinalizeStatus::DiscardedOk,
                            backstop_commit_deadline,
                            #[cfg(test)]
                            verified_targets,
                        };
                        #[cfg(not(test))]
                        let _ = verified_targets;
                        if let Err(reason) = verify_mobile_commit_gate(&prepared, Instant::now()) {
                            restore_if_same_document_unowned(
                                state,
                                window,
                                &approved,
                                &operation_id,
                            );
                            return MobileCommitPrepareOutcome::Aborted {
                                reason: reason.to_string(),
                            };
                        }
                        return MobileCommitPrepareOutcome::Ready(prepared);
                    }
                    PrepareStepOutcome::Stale { .. } => {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: "stale".to_string(),
                        };
                    }
                    PrepareStepOutcome::RemoveFailed { .. } => {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: "remove_failed".to_string(),
                        };
                    }
                    PrepareStepOutcome::Error { not_frozen, .. } => {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: if not_frozen {
                                "not_frozen".to_string()
                            } else {
                                "finalize_error".to_string()
                            },
                        };
                    }
                    _ => {
                        restore_if_same_document_unowned(state, window, &approved, &operation_id);
                        return MobileCommitPrepareOutcome::Aborted {
                            reason: "discard_aborted".to_string(),
                        };
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Core navigation staging, commit, failure, and 150 s departure bound
// ---------------------------------------------------------------------------

/// Summary returned when `stage_pending_navigation_core` claims a dispatch.
#[derive(Debug, Clone)]
pub(crate) struct StagedDispatch {
    pub dispatch_id: u64,
    pub dispatched_url: url::Url,
    #[cfg(test)]
    pub committed_gen: u64,
    #[cfg(any(target_os = "ios", test))]
    pub left_listening_launcher: bool,
    #[cfg(any(target_os = "ios", test))]
    pub has_recovery_ops: bool,
    #[cfg(any(target_os = "ios", test))]
    pub committed_url: Option<url::Url>,
}

/// Atomically check `claim`, bump `dispatch_id` and `navigation_epoch`, retire
/// report waiters and adopt active finalize waiters for the outgoing document,
/// write `pending_show_card` when requested, and stage `PendingNavigationTicket`
/// without mutating `CommittedDocumentState`.
pub(crate) fn stage_pending_navigation_core(
    state: &AppState,
    target_url: url::Url,
    claim: NavigationClaim,
    mut meta: StagedNavigationMeta,
) -> Result<StagedDispatch, String> {
    let staged = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        if let NavigationClaim::Exact(expected) = claim {
            if nav.committed.committed_gen != expected.page_generation
                || nav.navigation_epoch != expected.navigation_epoch
            {
                return Err("navigation was superseded".to_string());
            }
        }
        nav.next_dispatch_id = nav.next_dispatch_id.saturating_add(1);
        let dispatch_id = nav.next_dispatch_id;
        nav.navigation_epoch = nav.navigation_epoch.saturating_add(1);
        nav.non_parking_reload = None;
        let from_committed_gen = nav.committed.committed_gen;

        let prev = nav.pending.take();
        let prev_left_launcher = prev.as_ref().is_some_and(|p| p.left_listening_launcher);
        let prev_wrote_show_card = prev.as_ref().is_some_and(|p| p.pending_show_card_written);
        let left_listening_launcher = nav.committed.launcher_listening || prev_left_launcher;

        state.close_preflight.retire_reports_only();
        let retired_finalizes = state
            .close_preflight
            .retire_finalizes_for_gen(from_committed_gen);
        let handoff_ops = state
            .close_preflight
            .take_handoff_ops_for_gen(nav.native_incarnation, from_committed_gen);

        // Adopt our prepared commit, any recovery ops carried by an overtaken
        // dispatch leaving the same document, any in-flight finalize ops
        // retired on this document, and any already-replied finalize ops waiting
        // in the finalize-to-staging handoff so provisional failure restores all
        // of them and an overtaking forced departure owns them atomically.
        let mut recovery_ops: Vec<PendingRecoveryOp> = Vec::new();
        let mut push_unique = |op: PendingRecoveryOp| {
            if !recovery_ops
                .iter()
                .any(|existing| existing.operation_id == op.operation_id)
            {
                recovery_ops.push(op);
            }
        };
        if let Some(prepared) = meta.prepared_commit.take() {
            push_unique(prepared.into_recovery_op(dispatch_id));
        }
        if let Some(prev_ticket) = prev {
            for mut prev_op in prev_ticket.recovery_ops {
                if prev_op.from_committed_gen == from_committed_gen {
                    prev_op.dispatch_id = dispatch_id;
                    push_unique(prev_op);
                }
            }
        }
        for (operation_id, request_id, document_id) in retired_finalizes {
            push_unique(PendingRecoveryOp {
                dispatch_id,
                from_committed_gen,
                operation_id,
                request_id,
                document_id,
            });
        }
        for (operation_id, request_id, document_id) in handoff_ops {
            push_unique(PendingRecoveryOp {
                dispatch_id,
                from_committed_gen,
                operation_id,
                request_id,
                document_id,
            });
        }
        #[cfg(any(target_os = "ios", test))]
        let has_recovery_ops = !recovery_ops.is_empty();

        let pending_show_card_written = match meta.pending_show_card.take() {
            Some(card) => {
                *lock_or_recover(&state.pending_show_card) = Some(card);
                true
            }
            None => {
                if prev_wrote_show_card {
                    lock_or_recover(&state.pending_show_card).take();
                }
                false
            }
        };

        let target_selected_wireguard = meta.target_selected_wireguard.take().map(|spec| {
            crate::wireguard::Selected::for_pending(
                spec.id,
                spec.origin,
                spec.generation,
                dispatch_id,
            )
        });

        #[cfg(any(target_os = "ios", target_os = "android", test))]
        let active_load_seq_at_dispatch = nav.android_active_load.as_ref().map(|a| a.load_seq);
        let mut target_url = target_url;
        let launcher_dispatch_marker = if is_loopback_launcher_url(state, &target_url)
            && (cfg!(target_os = "android") || meta.departure_tx.is_some())
        {
            Some(attach_launcher_dispatch_marker(
                &mut target_url,
                dispatch_id,
            ))
        } else {
            None
        };

        nav.pending = Some(PendingNavigationTicket {
            dispatch_id,
            from_committed_gen,
            target_url: target_url.clone(),
            launcher_dispatch_marker,
            #[cfg(any(target_os = "ios", target_os = "android", test))]
            active_load_seq_at_dispatch,
            target_selected_wireguard,
            target_last_remote_origin: meta.target_last_remote_origin.take(),
            target_computers_error_page: meta.target_computers_error_page,
            target_transport_seed: meta.target_transport_seed.take(),
            pending_show_card_written,
            recovery_ops,
            departure_tx: meta.departure_tx.take(),
            left_listening_launcher,
            phase: PendingNavPhase::Dispatched,
            target_revoked: false,
            expired: false,
        });

        StagedDispatch {
            dispatch_id,
            dispatched_url: target_url,
            #[cfg(test)]
            committed_gen: from_committed_gen,
            #[cfg(any(target_os = "ios", test))]
            left_listening_launcher,
            #[cfg(any(target_os = "ios", test))]
            has_recovery_ops,
            #[cfg(any(target_os = "ios", test))]
            committed_url: nav.committed.url.clone(),
        }
    };
    #[cfg(test)]
    state.pending_dispatch_notify.notify_waiters();
    Ok(staged)
}

/// Result of applying a proven navigation commit.
#[derive(Debug, Clone)]
pub(crate) struct CommitNavigationResult {
    pub committed: bool,
    #[cfg(test)]
    pub committed_gen: u64,
    pub off_list: bool,
}

fn transport_seed_for_remote(
    state: &AppState,
    origin: &str,
    devserver_id: &str,
) -> PageTransportSeed {
    let proxy_generation = state
        .gateway_manager
        .fabric
        .get()
        .map_or(0, |fabric| fabric.proxy_listener_generation());
    if let Some((gateway_id, _, _)) = crate::gateway::parse_synthesized_id(devserver_id) {
        let ingress_instance = state
            .gateway_manager
            .fabric
            .get()
            .and_then(|fabric| fabric.target_ingress_instance(&gateway_id, origin));
        PageTransportSeed {
            origin: origin.to_string(),
            target: PageTransportTarget::Gateway { gateway_id },
            proxy_generation,
            ingress_instance,
        }
    } else {
        PageTransportSeed {
            origin: origin.to_string(),
            target: PageTransportTarget::Direct {
                devserver_id: devserver_id.to_string(),
            },
            proxy_generation,
            ingress_instance: None,
        }
    }
}

/// A marked launcher load still belongs to its dispatch even when suspend or a
/// loopback port rotation withdraws permission to commit.
fn marked_launcher_load(pending: &PendingNavigationTicket, url: &url::Url) -> bool {
    pending
        .launcher_dispatch_marker
        .as_deref()
        .is_some_and(|expected| launcher_dispatch_marker(url).as_deref() == Some(expected))
        && crate::same_page(&pending.target_url, url)
}

fn associated_android_seq(pending: &PendingNavigationTicket) -> Option<u64> {
    match &pending.phase {
        PendingNavPhase::AndroidStartedUnproven { load_seq, .. } => Some(*load_seq),
        PendingNavPhase::Dispatched => None,
    }
}

/// Check whether an observed URL identifies the load belonging to `pending`,
/// independent of whether commit permission was revoked or suspended.
fn pending_load_matches_url(
    state: &AppState,
    pending: &PendingNavigationTicket,
    url: &url::Url,
    old_committed_url: Option<&url::Url>,
) -> bool {
    if pending.launcher_dispatch_marker.is_some() {
        return marked_launcher_load(pending, url);
    }
    if is_loopback_launcher_url(state, &pending.target_url) {
        let marker_matches = match launcher_dispatch_marker(&pending.target_url) {
            Some(expected) => launcher_dispatch_marker(url).as_deref() == Some(expected.as_str()),
            None => true,
        };
        is_loopback_launcher_url(state, url) && marker_matches
    } else if pending.target_computers_error_page {
        *url == crate::computers_unavailable_url()
    } else if let Some((origin, _)) = pending.target_last_remote_origin.as_ref() {
        crate::navigation::http_origin(url).as_deref() == Some(origin.as_str())
            && !old_committed_url.is_some_and(|committed| {
                should_infer_url_revert(&pending.target_url, committed, url)
            })
    } else if pending.target_revoked {
        crate::navigation::http_origin(&pending.target_url)
            .as_deref()
            .is_some_and(|origin| {
                crate::navigation::http_origin(url).as_deref() == Some(origin)
                    && !old_committed_url.is_some_and(|committed| {
                        should_infer_url_revert(&pending.target_url, committed, url)
                    })
            })
    } else {
        #[cfg(test)]
        {
            same_url_ignoring_fragment(&pending.target_url, url)
        }
        #[cfg(not(test))]
        {
            false
        }
    }
}

/// Check whether an observed URL proves arrival at `pending`'s intended
/// destination and is still permitted to commit as `pending`.
fn pending_target_matches_url(
    state: &AppState,
    pending: &PendingNavigationTicket,
    url: &url::Url,
    old_committed_url: Option<&url::Url>,
) -> bool {
    if pending.target_revoked {
        return false;
    }
    if pending.launcher_dispatch_marker.is_some()
        || is_loopback_launcher_url(state, &pending.target_url)
    {
        is_loopback_launcher_url(state, &pending.target_url)
            && is_loopback_launcher_url(state, url)
            && state.listeners_proved.load(Ordering::Acquire)
            && pending_load_matches_url(state, pending, url, old_committed_url)
    } else {
        pending_load_matches_url(state, pending, url, old_committed_url)
    }
}

/// Apply a proven document replacement on `"main"` (iOS `PageLoadEvent::Started`,
/// Android `onPageCommitVisible` / `onPageFinished`, or mock test commit).
///
/// Enforces monotonic Android `load_seq` deduplication, revalidates live remote
/// ownership before promoting staged remote state, binds `departure_tx(true)`
/// to arrival at the pending destination, replays matching Android buffered
/// boot IPC, updates `main_transport_state` under `recovery_event_lock ->
/// main_transport_state`, and clears any stale `back_request`.
pub(crate) fn apply_commit_navigation_core(
    state: &AppState,
    committed_url: &url::Url,
    android_load_seq: Option<u64>,
) -> CommitNavigationResult {
    let url_origin = crate::navigation::http_origin(committed_url);

    let (
        committed_gen,
        nav_epoch,
        off_list,
        departure_tx,
        departure_ok,
        rollback_show_card,
        notify,
        transport_seed,
        replayed_recovery_acks,
        same_origin_remote_reseed,
    ) = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        if let Some(seq) = android_load_seq {
            if seq == 0
                || nav.is_android_seq_fenced(seq)
                || nav.is_android_seq_errored(seq)
                || is_launcher_dispatch_fenced(&nav, committed_url)
                || nav
                    .committed
                    .last_committed_android_load_seq
                    .is_some_and(|last| seq <= last)
            {
                return CommitNavigationResult {
                    committed: false,
                    #[cfg(test)]
                    committed_gen: nav.committed.committed_gen,
                    off_list: false,
                };
            }
            nav.committed.last_committed_android_load_seq = Some(seq);
        }

        // Sample origin allow-list ownership atomically inside `navigation_lock`
        // so full retirement cannot race past commit admission.
        let filter_allowed = crate::navigation::decide(committed_url, |origin| {
            crate::navigation::main_origin_allowed(state, origin)
        }) == crate::navigation::Decision::Allow;

        let old_committed_url = nav.committed.url.clone();
        let old_committed_remote = nav.committed.last_remote_origin.clone();
        let pending_policy_revoked = |p: &PendingNavigationTicket| -> bool {
            p.target_selected_wireguard
                .as_ref()
                .is_some_and(|sel| state.native_policy_generation(&sel.id) != sel.generation())
        };
        let pending_remote_owned = |p: &PendingNavigationTicket| -> bool {
            if p.target_revoked || pending_policy_revoked(p) {
                return false;
            }
            match p.target_last_remote_origin.as_ref() {
                Some((origin, devserver_id)) => {
                    url_origin.as_deref() == Some(origin.as_str())
                        && (state
                            .devservers
                            .entry_for_origin(origin)
                            .is_some_and(|(owner, _)| owner == *devserver_id)
                            || old_committed_remote.as_ref()
                                == Some(&(origin.clone(), devserver_id.clone())))
                }
                None => true,
            }
        };

        let pending_matches_revoked_origin = nav.pending.as_ref().is_some_and(|p| {
            (p.target_revoked || pending_policy_revoked(p))
                && url_origin.is_some()
                && crate::navigation::http_origin(&p.target_url) == url_origin
        });
        let pending_allowed = nav.pending.as_ref().is_some_and(|p| {
            if p.target_revoked || pending_policy_revoked(p) {
                false
            } else if p.launcher_dispatch_marker.is_some()
                || is_loopback_launcher_url(state, &p.target_url)
            {
                is_loopback_launcher_url(state, &p.target_url)
                    && is_loopback_launcher_url(state, committed_url)
                    && state.listeners_proved.load(Ordering::Acquire)
            } else if p.target_computers_error_page {
                *committed_url == crate::computers_unavailable_url()
            } else if p.target_last_remote_origin.is_some() {
                pending_remote_owned(p)
            } else {
                #[cfg(test)]
                {
                    same_url_ignoring_fragment(&p.target_url, committed_url)
                }
                #[cfg(not(test))]
                {
                    false
                }
            }
        });
        // Matching revocation dominates the entire allow decision (including
        // `filter_allowed` if a connection was reintroduced at that origin and
        // the parked-origin reconnect exception) so a revoked reload cannot
        // commit under stale state.
        let parked_origin_allowed = !pending_matches_revoked_origin
            && url_origin.as_deref().is_some_and(|origin| {
                nav.committed
                    .last_remote_origin
                    .as_ref()
                    .is_some_and(|(parked, _)| parked == origin)
            });
        let matches_pending = nav.pending.as_ref().is_some_and(|p| {
            let android_start_matches = match android_load_seq {
                Some(seq) => matches!(
                    p.phase,
                    PendingNavPhase::AndroidStartedUnproven { load_seq, .. } if load_seq == seq
                ),
                None => true,
            };
            android_start_matches
                && pending_target_matches_url(state, p, committed_url, old_committed_url.as_ref())
                && pending_remote_owned(p)
        });

        // A live connection can reappear while eviction is deferred. It
        // cannot authorize an organic load from the retired document.
        let retired_origin = nav.deferred_retirement == Some(nav.committed.committed_gen)
            && url_origin.is_some()
            && old_committed_url
                .as_ref()
                .and_then(crate::navigation::http_origin)
                == url_origin;
        let allowed = !pending_matches_revoked_origin
            && (!retired_origin || matches_pending)
            && (filter_allowed || parked_origin_allowed || pending_allowed);

        let buffered = match android_load_seq {
            Some(seq) => match nav.android_active_load.as_ref() {
                Some(active) if active.load_seq == seq => nav.android_active_load.take(),
                Some(active) if active.load_seq < seq => {
                    nav.android_active_load = None;
                    None
                }
                _ => None,
            },
            None => None,
        };

        nav.committed.committed_gen = nav.committed.committed_gen.saturating_add(1);
        nav.deferred_retirement = None;
        let new_committed_gen = nav.committed.committed_gen;
        let nav_epoch = nav.navigation_epoch;
        nav.non_parking_reload = None;
        nav.committed.document_support = DocumentSupport::Unregistered;
        nav.committed.launcher_listening = false;
        state.close_preflight.retire_active();

        let pending = nav.pending.take();
        let notify = Arc::clone(&nav.committed.support_notify);

        if !allowed {
            if pending_matches_revoked_origin
                && nav
                    .committed
                    .last_remote_origin
                    .as_ref()
                    .is_some_and(|(parked, _)| url_origin.as_deref() == Some(parked.as_str()))
            {
                nav.committed.last_remote_origin = None;
            }
            let (departure_tx, rollback_show_card) = match pending {
                Some(mut p) => (p.departure_tx.take(), p.pending_show_card_written),
                None => (None, false),
            };
            (
                new_committed_gen,
                nav_epoch,
                true,
                departure_tx,
                false,
                rollback_show_card,
                notify,
                None,
                Vec::new(),
                None,
            )
        } else {
            let mut departure_tx = None;
            let mut departure_ok = false;
            let mut rollback_show_card = false;
            let mut transport_seed = None;
            let mut reseed_remote = None;

            if matches_pending {
                let mut p = pending.expect("matches_pending implies Some");
                // Record the committed (post-redirect) URL rather than
                // target_url.
                nav.committed.url = Some(committed_url.clone());
                nav.committed.last_committed_dispatch_id = Some(p.dispatch_id);
                let mut selected_wg = p.target_selected_wireguard.take();
                if let Some(sel) = selected_wg.as_mut() {
                    sel.mark_committed(new_committed_gen);
                }
                nav.committed.selected_wireguard = selected_wg;
                nav.committed.last_remote_origin = p.target_last_remote_origin.take();
                nav.committed.computers_error_page = p.target_computers_error_page;
                departure_tx = p.departure_tx.take();
                departure_ok = !p.expired;
                transport_seed = p.target_transport_seed.take();
            } else {
                if let Some(mut p) = pending {
                    // A superseding allowed URL committed instead of pending's
                    // target: abort pending departure proof and roll back any
                    // launcher card staged for it.
                    departure_tx = p.departure_tx.take();
                    departure_ok = false;
                    rollback_show_card = p.pending_show_card_written;
                }
                nav.committed.last_committed_dispatch_id = None;
                let prev_origin = old_committed_url
                    .as_ref()
                    .and_then(crate::navigation::http_origin);
                nav.committed.url = Some(committed_url.clone());
                if is_loopback_launcher_url(state, committed_url) {
                    nav.committed.selected_wireguard = None;
                    nav.committed.last_remote_origin = None;
                    nav.committed.computers_error_page = false;
                } else if *committed_url == crate::computers_unavailable_url() {
                    nav.committed.selected_wireguard = None;
                    nav.committed.last_remote_origin = None;
                    nav.committed.computers_error_page = true;
                } else if prev_origin != url_origin {
                    nav.committed.computers_error_page = false;
                    if nav
                        .committed
                        .last_remote_origin
                        .as_ref()
                        .is_some_and(|(o, _)| url_origin.as_deref() != Some(o.as_str()))
                    {
                        nav.committed.last_remote_origin = None;
                        nav.committed.selected_wireguard = None;
                    }
                    if nav.committed.last_remote_origin.is_none() {
                        if let Some(origin) = url_origin.as_deref() {
                            if let Some((owner_id, _)) = state.devservers.entry_for_origin(origin) {
                                nav.committed.last_remote_origin =
                                    Some((origin.to_string(), owner_id.clone()));
                                reseed_remote = Some((origin.to_string(), owner_id));
                            }
                        }
                    } else if let Some((origin, id)) = nav.committed.last_remote_origin.clone() {
                        if url_origin.as_deref() == Some(origin.as_str()) {
                            if let Some(sel) = nav.committed.selected_wireguard.as_mut() {
                                sel.mark_committed(new_committed_gen);
                            }
                            reseed_remote = Some((origin, id));
                        }
                    }
                } else if let Some((origin, id)) = nav.committed.last_remote_origin.clone() {
                    if url_origin.as_deref() == Some(origin.as_str()) {
                        if let Some(sel) = nav.committed.selected_wireguard.as_mut() {
                            sel.mark_committed(new_committed_gen);
                        }
                        reseed_remote = Some((origin, id));
                    }
                }
            }

            let mut recovery_acks: Vec<Option<u64>> = Vec::new();
            if let Some(buf) = buffered {
                let matches_load =
                    same_url_ignoring_token_and_fragment(&buf.started_url, committed_url);
                if matches_load && !is_non_editable_mobile_url(state, committed_url) {
                    for event in buf.events {
                        match event {
                            BootIpcEvent::NativeVocabulary { preflight_protocol } => {
                                nav.committed.document_support = apply_native_vocabulary_transition(
                                    &nav.committed.document_support,
                                    preflight_protocol,
                                );
                            }
                            BootIpcEvent::ClosePreflightRegister {
                                document_id,
                                protocol_version,
                                recovery_listener_ready,
                                acknowledged_replacement_generation,
                            } => match apply_register_transition(
                                &nav.committed.document_support,
                                document_id,
                                protocol_version,
                            ) {
                                Ok((next, _)) => {
                                    nav.committed.document_support = next;
                                    if recovery_listener_ready {
                                        recovery_acks.push(acknowledged_replacement_generation);
                                    }
                                }
                                Err((next, _)) => {
                                    nav.committed.document_support = next;
                                }
                            },
                        }
                    }
                }
            }

            (
                new_committed_gen,
                nav_epoch,
                false,
                departure_tx,
                departure_ok,
                rollback_show_card,
                notify,
                transport_seed,
                recovery_acks,
                reseed_remote,
            )
        }
    };

    if let Some(tx) = departure_tx {
        let _ = tx.send(departure_ok);
    }
    if rollback_show_card {
        lock_or_recover(&state.pending_show_card).take();
    }
    notify.notify_waiters();

    let resolved_seed = transport_seed.or_else(|| {
        same_origin_remote_reseed.map(|(origin, id)| transport_seed_for_remote(state, &origin, &id))
    });
    {
        let _events = lock_or_recover(&state.recovery_event_lock);
        let mut transport = lock_or_recover(&state.main_transport_state);
        let can_update = transport
            .as_ref()
            .is_none_or(|existing| existing.committed_gen < committed_gen);
        if can_update {
            *transport = resolved_seed.map(|seed| PageTransportState {
                committed_gen,
                navigation_epoch: nav_epoch,
                origin: seed.origin,
                target: seed.target,
                proxy_generation: seed.proxy_generation,
                ingress_instance: seed.ingress_instance,
                ready_replacement_generation: 0,
                acknowledged_generation: 0,
                latest_ready_sequence: None,
                js_listener_ready: false,
                pending_ready_clear: false,
            });
            if let Some(st) = transport.as_mut() {
                for ack_gen in replayed_recovery_acks {
                    st.js_listener_ready = true;
                    if let Some(ack) = ack_gen {
                        st.acknowledged_generation = st
                            .acknowledged_generation
                            .max(ack.min(st.ready_replacement_generation));
                    }
                }
            }
        }
    }

    reset_back_request_if_stale(state, Some(committed_gen));

    CommitNavigationResult {
        committed: true,
        #[cfg(test)]
        committed_gen,
        off_list,
    }
}

/// Result of failing a pending navigation dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FailPendingResult {
    pub matched: bool,
    pub committed_gen: u64,
    pub left_listening_launcher: bool,
}

/// Fail `failed_dispatch_id` if and only if it is still the active pending
/// navigation.
///
/// Rolls back the staged launcher card and signals failed departure. A
/// surviving page gets its recovery operations back unless its connection
/// retired, in which case the UI must finish evicting that generation.
/// Timeout recording holds `navigation_lock` before `close_preflight`.
pub(crate) fn apply_fail_pending_navigation_core<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    failed_dispatch_id: u64,
    timed_out: bool,
) -> FailPendingResult {
    let (failed, committed_gen, retired) = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        let matches = nav
            .pending
            .as_ref()
            .is_some_and(|pending| pending.dispatch_id == failed_dispatch_id);
        if !matches {
            return FailPendingResult {
                matched: false,
                committed_gen: nav.committed.committed_gen,
                left_listening_launcher: false,
            };
        }
        let Some(failed) = nav.pending.take() else {
            return FailPendingResult {
                matched: false,
                committed_gen: nav.committed.committed_gen,
                left_listening_launcher: false,
            };
        };
        let associated_seq = associated_android_seq(&failed);
        if timed_out {
            // Strict lock order: `navigation_lock -> close_preflight`.
            state
                .close_preflight
                .mark_dispatch_timed_out(failed_dispatch_id);
            if let Some(seq) = associated_seq {
                nav.fence_android_load_seq(seq);
            }
            if let Some(marker) = failed.launcher_dispatch_marker.clone() {
                nav.fence_launcher_dispatch_marker(marker);
            }
        }
        // Clear only the Android active load associated with this failed
        // dispatch so a surviving page can re-register cleanly without wiping a
        // newer unrelated load.
        let clear_active = nav
            .android_active_load
            .as_ref()
            .is_some_and(|active| associated_seq == Some(active.load_seq));
        if clear_active {
            nav.android_active_load = None;
        }
        let generation = nav.committed.committed_gen;
        (
            failed,
            generation,
            nav.deferred_retirement == Some(generation),
        )
    };

    if failed.pending_show_card_written {
        lock_or_recover(&state.pending_show_card).take();
    }
    if !retired && !failed.recovery_ops.is_empty() {
        if let Some(window) = app.get_webview_window("main") {
            for op in failed.recovery_ops {
                if op.dispatch_id == failed_dispatch_id && op.from_committed_gen == committed_gen {
                    dispatch_resume_and_restore_op(
                        &window,
                        &op.operation_id,
                        &op.request_id,
                        &op.document_id,
                    );
                }
            }
        }
    }
    if let Some(tx) = failed.departure_tx {
        let _ = tx.send(false);
    }

    if retired && !failed.target_computers_error_page {
        crate::navigation::retry_deferred_retirement(
            app,
            committed_gen,
            failed.launcher_dispatch_marker.is_some()
                || is_loopback_launcher_url(state, &failed.target_url),
        );
    }

    FailPendingResult {
        matched: true,
        committed_gen,
        left_listening_launcher: failed.left_listening_launcher,
    }
}

/// Expire `dispatch_id` if it is still pending: refuse the caller immediately
/// at expiry before posting the UI stop, track the active stop attempt so
/// synchronous callbacks inside `stop_webview_loading` are discarded on stop
/// proof or reconciled on stop failure, and fence only the expiring dispatch's
/// own load identity without blocking unrelated active loads.
#[cfg(any(target_os = "ios", target_os = "android", test))]
pub(crate) fn expire_pending_navigation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: Arc<AppState>,
    dispatch_id: u64,
) {
    let (still_pending, departure_tx) = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        match nav.pending.as_mut() {
            Some(pending) if pending.dispatch_id == dispatch_id => {
                pending.expired = true;
                // Strict lock order: `navigation_lock -> close_preflight`.
                state.close_preflight.mark_dispatch_timed_out(dispatch_id);
                (true, pending.departure_tx.take())
            }
            _ => (false, None),
        }
    };
    if let Some(tx) = departure_tx {
        let _ = tx.send(false);
    }
    if !still_pending {
        return;
    }

    let app_for_ui = app.clone();
    let state_for_ui = Arc::clone(&state);
    let ui_closure = move || {
        let stop_context = {
            let mut nav = lock_or_recover(&state_for_ui.navigation_lock);
            let Some(pending) = nav.pending.as_ref() else {
                return;
            };
            if pending.dispatch_id != dispatch_id {
                return;
            }
            let active_load_seq_at_dispatch = pending.active_load_seq_at_dispatch;
            let associated_seq = associated_android_seq(pending);
            if nav.android_active_load.as_ref().is_some_and(|active| {
                Some(active.load_seq) != associated_seq
                    && active.load_seq > active_load_seq_at_dispatch.unwrap_or(0)
            }) {
                // A strictly newer unrelated load has taken over the WebView
                // after this dispatch. stopLoading applies to the whole view,
                // so only retire our own dispatch.
                drop(nav);
                crate::fail_pending_navigation_with_timeout(
                    &app_for_ui,
                    &state_for_ui,
                    dispatch_id,
                    true,
                );
                return;
            }
            let target_marker = pending.launcher_dispatch_marker.clone();
            nav.stopping_dispatch = Some(crate::state::PendingStopAttempt {
                dispatch_id,
                associated_seq,
                observed_terminal_error: false,
                observed_commit: None,
            });
            (associated_seq, active_load_seq_at_dispatch, target_marker)
        };
        let (initial_associated_seq, active_load_seq_at_dispatch, target_marker) = stop_context;

        tracing::warn!(
            dispatch_id,
            "pending mobile departure exceeded bound; stopping WebView load and restoring"
        );
        match state_for_ui
            .platform()
            .and_then(|platform| platform.stop_webview_loading("main"))
        {
            Ok(()) => {
                {
                    let mut nav = lock_or_recover(&state_for_ui.navigation_lock);
                    let attempt = nav
                        .stopping_dispatch
                        .take_if(|attempt| attempt.dispatch_id == dispatch_id);
                    if let Some(seq) = attempt
                        .and_then(|a| a.associated_seq)
                        .or(initial_associated_seq)
                    {
                        nav.fence_android_load_seq(seq);
                    }
                    if let Some(marker) = target_marker {
                        nav.fence_launcher_dispatch_marker(marker);
                    }
                    if active_load_seq_at_dispatch.is_some_and(|seq_at_dispatch| {
                        nav.android_active_load
                            .as_ref()
                            .is_some_and(|active| active.load_seq <= seq_at_dispatch)
                    }) {
                        nav.android_active_load = None;
                    }
                }
                crate::fail_pending_navigation_with_timeout(
                    &app_for_ui,
                    &state_for_ui,
                    dispatch_id,
                    true,
                );
            }
            Err(error) => {
                tracing::warn!(
                    dispatch_id,
                    %error,
                    "stopping timed-out WebView departure failed; reconciling callbacks or retaining ownership"
                );
                let (departure_tx, reconcile_error, reconcile_commit) = {
                    let mut nav = lock_or_recover(&state_for_ui.navigation_lock);
                    let attempt = nav
                        .stopping_dispatch
                        .take_if(|attempt| attempt.dispatch_id == dispatch_id);
                    let matches = nav
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.dispatch_id == dispatch_id);
                    if matches {
                        state_for_ui
                            .close_preflight
                            .mark_dispatch_timed_out(dispatch_id);
                        let tx = nav
                            .pending
                            .as_mut()
                            .and_then(|pending| pending.departure_tx.take());
                        let observed_error =
                            attempt.as_ref().is_some_and(|a| a.observed_terminal_error);
                        let observed_commit = if observed_error {
                            None
                        } else {
                            attempt.and_then(|a| a.observed_commit)
                        };
                        (tx, observed_error, observed_commit)
                    } else {
                        (None, false, None)
                    }
                };
                if let Some(tx) = departure_tx {
                    let _ = tx.send(false);
                }
                if reconcile_error {
                    crate::fail_pending_navigation_with_timeout(
                        &app_for_ui,
                        &state_for_ui,
                        dispatch_id,
                        true,
                    );
                } else if let Some((commit_seq, commit_url)) = reconcile_commit {
                    crate::commit_navigation(
                        &app_for_ui,
                        &state_for_ui,
                        &commit_url,
                        Some(commit_seq),
                    );
                }
            }
        }
    };

    #[cfg(test)]
    let posted = {
        let hook = state.main_thread_dispatch_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(Box::new(ui_closure))
        } else {
            app.run_on_main_thread(ui_closure)
                .map_err(|err| err.to_string())
        }
    };
    #[cfg(not(test))]
    let posted = app
        .run_on_main_thread(ui_closure)
        .map_err(|err| err.to_string());

    if let Err(error) = posted {
        tracing::warn!(
            dispatch_id,
            %error,
            "dispatching timed-out departure expiry onto main thread failed; refusing removal and retaining ownership"
        );
        let departure_tx = {
            let mut nav = lock_or_recover(&state.navigation_lock);
            nav.pending.as_mut().and_then(|pending| {
                if pending.dispatch_id == dispatch_id {
                    state.close_preflight.mark_dispatch_timed_out(dispatch_id);
                    pending.departure_tx.take()
                } else {
                    None
                }
            })
        };
        if let Some(tx) = departure_tx {
            let _ = tx.send(false);
        }
    }
}

/// Arm a dispatch-specific deadline independent of WebView event-loop reads.
#[cfg(any(target_os = "android", target_os = "ios", test))]
pub(crate) fn spawn_departure_bound<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    dispatch_id: u64,
) -> tokio::time::Instant {
    let bound = {
        #[cfg(test)]
        {
            state.uncommitted_bound()
        }
        #[cfg(not(test))]
        {
            UNCOMMITTED_DEPARTURE_BOUND
        }
    };
    let deadline = tokio::time::Instant::now() + bound;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        expire_pending_navigation(&app, state, dispatch_id);
    });
    deadline
}

// ---------------------------------------------------------------------------
// Public platform Back and Android lifecycle entry points
// ---------------------------------------------------------------------------

/// Handle a platform Back or iOS left-edge swipe gesture on `"main"`.
///
/// Safe to invoke synchronously on Android's Java UI thread or iOS's main
/// thread: reads committed state under short leaf locks and never calls the
/// blocking `window.url()` getter. Coalesces duplicate Back gestures for the
/// same committed document generation.
pub fn request_back_to_computers<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(window) = app.get_webview_window("main") else {
        tracing::warn!("back gesture with no main window");
        return;
    };
    let Some(state_handle) = app.try_state::<Arc<AppState>>() else {
        tracing::warn!("back gesture with no mobile state");
        return;
    };
    let state = Arc::clone(state_handle.inner());

    let (ticket, committed_url, support, computers_error_page) = {
        let nav = lock_or_recover(&state.navigation_lock);
        (
            NavigationTicket {
                page_generation: nav.committed.committed_gen,
                navigation_epoch: nav.navigation_epoch,
            },
            nav.committed.url.clone(),
            nav.committed.document_support.clone(),
            nav.committed.computers_error_page,
        )
    };

    if state.listeners_proved.load(Ordering::Acquire) {
        if let (Ok(home), Some(current)) = (
            crate::mobile_auth::mobile_launcher_url(&state),
            committed_url.as_ref(),
        ) {
            if crate::same_page(current, &home) {
                return;
            }
        }
    }

    let bypass_immediately = computers_error_page
        || matches!(
            classify_mobile_support_sync(
                &state,
                committed_url.as_ref(),
                ticket.page_generation,
                state.native_incarnation(),
                &support,
                true,
            ),
            SupportClassification::Bypass { .. }
        );

    if bypass_immediately {
        if !state.listeners_proved.load(Ordering::Acquire) {
            crate::show_computers_unavailable(&window, &state);
            crate::mobile_auth::schedule_listener_recovery(app);
            return;
        }
        let claim = if computers_error_page {
            NavigationClaim::Force
        } else {
            NavigationClaim::Exact(ticket)
        };
        if let Err(error) =
            crate::mobile_auth::navigate_main_to_launcher_with_claim(app, &window, &state, claim)
        {
            tracing::warn!(%error, "back-to-Computers bypass navigation failed");
        }
        return;
    }

    let (request_id, stale_prompt_id) = {
        let mut back = lock_or_recover(&state.back_request);
        match &back.phase {
            BackRequestPhase::Draining {
                page_generation, ..
            }
            | BackRequestPhase::Prompting {
                page_generation, ..
            } if *page_generation == ticket.page_generation => {
                // Single-flight coalescing across both the drain window and
                // pre-presentation UI queue window.
                return;
            }
            BackRequestPhase::Prompting { request_id, .. } => {
                let stale = *request_id;
                let req_id = back.next_id();
                back.phase = BackRequestPhase::Draining {
                    request_id: req_id,
                    page_generation: ticket.page_generation,
                };
                (req_id, Some(stale))
            }
            BackRequestPhase::Draining { .. } | BackRequestPhase::Idle => {
                let req_id = back.next_id();
                back.phase = BackRequestPhase::Draining {
                    request_id: req_id,
                    page_generation: ticket.page_generation,
                };
                (req_id, None)
            }
        }
    };
    if let Some(stale_id) = stale_prompt_id {
        if let Ok(platform) = state.platform() {
            platform.dismiss_back_confirm(stale_id);
        }
    }

    let mut guard = BackRequestGuard::new(Arc::clone(&state), request_id, ticket.page_generation);
    let task_app = app.clone();
    let task_state = Arc::clone(&state);
    let task_window = window.clone();

    tauri::async_runtime::spawn(async move {
        let classification =
            await_mobile_boot_evidence(&task_state, ticket.page_generation, true).await;
        match classification {
            SupportClassification::Bypass { .. } => {
                if let Err(error) =
                    crate::mobile_auth::ensure_computers_listener_for_leave(&task_app, &task_state)
                        .await
                {
                    tracing::warn!(%error, "launcher unavailable during native Back; staying on page");
                    return;
                }
                let _ = crate::mobile_auth::mobile_back_to_computers_for_native_back(
                    &task_app,
                    &task_state,
                    NavigationClaim::Exact(ticket),
                    None,
                )
                .await;
            }
            SupportClassification::Unverified(reason) => {
                if prompt_unverified_from_draining(
                    &task_state,
                    request_id,
                    ticket.page_generation,
                    &mut guard,
                    &reason,
                )
                .await
                {
                    if let Err(error) = crate::mobile_auth::ensure_computers_listener_for_leave(
                        &task_app,
                        &task_state,
                    )
                    .await
                    {
                        tracing::warn!(%error, "launcher unavailable after native Back confirm; staying on page");
                        return;
                    }
                    let _ = crate::mobile_auth::mobile_back_to_computers_for_native_back(
                        &task_app,
                        &task_state,
                        NavigationClaim::Exact(ticket),
                        None,
                    )
                    .await;
                }
            }
            SupportClassification::Current {
                committed_gen,
                native_incarnation,
                document_id,
            } => {
                let ack_timeout = mobile_ack_timeout(&task_state);
                match run_window_report(
                    &task_state,
                    &task_window,
                    native_incarnation,
                    committed_gen,
                    document_id,
                    ClosePreflightAction::SwitchComputers,
                    ClosePreflightMode::Interactive,
                    NORMAL_DRAIN_MS,
                    ActiveTransferKind::None,
                    ack_timeout,
                    DRAIN_DEADLINE,
                )
                .await
                {
                    WindowReportResult::Reported {
                        document_id,
                        report,
                    } => {
                        let Some(decision) = report.parsed_decision() else {
                            return;
                        };
                        if decision == ClosePreflightDecision::Cancel {
                            return;
                        }
                        if let Err(error) = crate::mobile_auth::ensure_computers_listener_for_leave(
                            &task_app,
                            &task_state,
                        )
                        .await
                        {
                            tracing::warn!(%error, "launcher unavailable during native Back prep; staying on page");
                            return;
                        }
                        let approved = ApprovedMobilePreflight {
                            committed_gen,
                            native_incarnation,
                            document_id,
                            decision,
                            report,
                            action: ClosePreflightAction::SwitchComputers,
                            drain_ms: NORMAL_DRAIN_MS,
                        };
                        match run_mobile_commit_prepare(
                            &task_state,
                            &task_window,
                            approved,
                            ActiveTransferKind::None,
                        )
                        .await
                        {
                            MobileCommitPrepareOutcome::Ready(prepared) => {
                                let _ =
                                    crate::mobile_auth::mobile_back_to_computers_for_native_back(
                                        &task_app,
                                        &task_state,
                                        NavigationClaim::Exact(ticket),
                                        Some(prepared),
                                    )
                                    .await;
                            }
                            MobileCommitPrepareOutcome::Aborted { reason } => {
                                tracing::debug!(%reason, "native Back commit prepare aborted");
                            }
                        }
                    }
                    WindowReportResult::Unverified(reason) => {
                        if matches!(reason, UnverifiedReason::NavigationChanged) {
                            return;
                        }
                        if prompt_unverified_from_draining(
                            &task_state,
                            request_id,
                            ticket.page_generation,
                            &mut guard,
                            &reason,
                        )
                        .await
                        {
                            if let Err(error) =
                                crate::mobile_auth::ensure_computers_listener_for_leave(
                                    &task_app,
                                    &task_state,
                                )
                                .await
                            {
                                tracing::warn!(%error, "launcher unavailable after unverified Back confirm; staying on page");
                                return;
                            }
                            let _ = crate::mobile_auth::mobile_back_to_computers_for_native_back(
                                &task_app,
                                &task_state,
                                NavigationClaim::Exact(ticket),
                                None,
                            )
                            .await;
                        }
                    }
                }
            }
        }
    });
}

/// Settle a presented native Back confirmation alert for
/// `request_id`.
pub fn settle_back_confirm<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    request_id: u64,
    proceed: bool,
) {
    let Some(state_handle) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let state = Arc::clone(state_handle.inner());
    let current_gen = state.committed_gen();
    let settled = {
        let mut back = lock_or_recover(&state.back_request);
        match &mut back.phase {
            BackRequestPhase::Prompting {
                request_id: active_id,
                page_generation,
                reply_tx,
            } if *active_id == request_id => {
                let page_gen = *page_generation;
                let tx = reply_tx.take();
                back.phase = BackRequestPhase::Idle;
                Some((page_gen, tx))
            }
            _ => None,
        }
    };
    let Some((page_gen, reply_tx)) = settled else {
        return;
    };
    let should_proceed = proceed && page_gen == current_gen;
    if let Some(tx) = reply_tx {
        let _ = tx.send(should_proceed);
    } else if should_proceed {
        let app_clone = app.clone();
        let ticket = NavigationTicket {
            page_generation: page_gen,
            navigation_epoch: state.navigation_epoch(),
        };
        tauri::async_runtime::spawn(async move {
            if crate::mobile_auth::ensure_computers_listener_for_leave(&app_clone, &state)
                .await
                .is_ok()
            {
                let _ = crate::mobile_auth::mobile_back_to_computers_for_native_back(
                    &app_clone,
                    &state,
                    NavigationClaim::Exact(ticket),
                    None,
                )
                .await;
            }
        });
    }
}

/// Handle Android `MainActivity.onWebViewCreate` attaching a fresh WebView.
pub fn on_android_webview_attached<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let (notify, old_pending) = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        nav.native_incarnation = nav.native_incarnation.saturating_add(1);
        nav.committed.committed_gen = nav.committed.committed_gen.saturating_add(1);
        nav.committed.document_support = DocumentSupport::Unregistered;
        nav.committed.launcher_listening = false;
        nav.committed.last_committed_android_load_seq = None;
        nav.deferred_retirement = None;
        nav.android_active_load = None;
        nav.fenced_android_load_seqs.clear();
        nav.errored_android_load_seqs.clear();
        nav.fenced_launcher_dispatch_markers.clear();
        #[cfg(any(target_os = "ios", target_os = "android", test))]
        {
            nav.stopping_dispatch = None;
        }
        nav.non_parking_reload = None;
        let old = nav.pending.take();
        state.close_preflight.retire_active();
        (Arc::clone(&nav.committed.support_notify), old)
    };
    if let Some(mut p) = old_pending {
        if let Some(tx) = p.departure_tx.take() {
            let _ = tx.send(false);
        }
    }
    notify.notify_waiters();
    {
        let _events = lock_or_recover(&state.recovery_event_lock);
        *lock_or_recover(&state.main_transport_state) = None;
    }
    reset_back_request_if_stale(state.inner(), None);
}

/// Handle Android `MainActivity.onDestroy` / bridge detach.
pub fn on_android_activity_destroyed<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let notify = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        nav.non_parking_reload = None;
        state.close_preflight.retire_active();
        Arc::clone(&nav.committed.support_notify)
    };
    notify.notify_waiters();
    reset_back_request_if_stale(state.inner(), None);
}

fn android_active_load_matches_url(
    state: &AppState,
    active: &BufferedBootIpc,
    observed: &url::Url,
) -> bool {
    if same_url_ignoring_token_and_fragment(&active.started_url, observed) {
        return true;
    }
    if is_loopback_launcher_url(state, &active.started_url)
        || is_loopback_launcher_url(state, observed)
    {
        return false;
    }
    crate::navigation::http_origin(&active.started_url).is_some_and(|origin| {
        crate::navigation::http_origin(observed).as_deref() == Some(origin.as_str())
    })
}

fn is_launcher_dispatch_fenced(nav: &crate::state::NavigationState, url: &url::Url) -> bool {
    launcher_dispatch_marker(url)
        .is_some_and(|marker| nav.is_launcher_dispatch_marker_fenced(&marker))
}

#[cfg(any(target_os = "ios", target_os = "android", test))]
fn callback_matches_stopping_dispatch(
    state: &AppState,
    nav: &crate::state::NavigationState,
    load_seq: u64,
    observed_url: &url::Url,
) -> bool {
    let Some(attempt) = nav.stopping_dispatch.as_ref() else {
        return false;
    };
    if attempt.associated_seq == Some(load_seq) {
        return true;
    }
    nav.pending.as_ref().is_some_and(|pending| {
        pending.dispatch_id == attempt.dispatch_id
            && (pending_load_matches_url(state, pending, observed_url, nav.committed.url.as_ref())
                || same_url_ignoring_token_and_fragment(&pending.target_url, observed_url))
    })
}

fn apply_android_page_started_core(state: &AppState, load_seq: u64, started_url: url::Url) {
    if load_seq == 0 {
        return;
    }
    let mut nav = lock_or_recover(&state.navigation_lock);
    if nav.is_android_seq_fenced(load_seq)
        || nav.is_android_seq_errored(load_seq)
        || is_launcher_dispatch_fenced(&nav, &started_url)
        || nav
            .committed
            .last_committed_android_load_seq
            .is_some_and(|last| load_seq <= last)
    {
        return;
    }
    let ambiguous_error = nav.android_active_load.as_ref().is_some_and(|active| {
        active.load_seq != load_seq
            && same_url_ignoring_token_and_fragment(&active.started_url, &started_url)
    });
    nav.android_active_load = Some(BufferedBootIpc {
        started_url: started_url.clone(),
        load_seq,
        ambiguous_error,
        events: Vec::new(),
    });
    let old_committed_url = nav.committed.url.clone();
    let matched_pending_dispatch_id = if let Some(pending) = nav.pending.as_mut() {
        if pending_load_matches_url(state, pending, &started_url, old_committed_url.as_ref()) {
            pending.phase = PendingNavPhase::AndroidStartedUnproven {
                load_seq,
                started_url,
            };
            Some(pending.dispatch_id)
        } else {
            None
        }
    } else {
        None
    };
    #[cfg(any(target_os = "ios", target_os = "android", test))]
    if let (Some(dispatch_id), Some(attempt)) =
        (matched_pending_dispatch_id, nav.stopping_dispatch.as_mut())
    {
        if attempt.dispatch_id == dispatch_id {
            attempt.associated_seq = Some(load_seq);
        }
    }
    #[cfg(not(any(target_os = "ios", target_os = "android", test)))]
    let _ = matched_pending_dispatch_id;
}

/// Handle Android `WebViewClient.onPageStarted` (unproven replacement).
///
/// Opens a per-load boot IPC buffer for both native-dispatched and organic
/// reloads, and transitions `pending` to `AndroidStartedUnproven` only when
/// the started URL matches the pending destination.
pub fn on_android_page_started<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    load_seq: u64,
    url: &str,
) {
    if load_seq == 0 {
        return;
    }
    let Ok(started_url) = url::Url::parse(url) else {
        return;
    };
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    apply_android_page_started_core(state.inner(), load_seq, started_url);
}

/// Handle Android `WebViewClient.onPageCommitVisible` (proven document
/// replacement on Android API >= 23).
pub fn on_android_commit_visible<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    load_seq: u64,
    url: &str,
) {
    if load_seq == 0 {
        return;
    }
    let Ok(committed_url) = url::Url::parse(url) else {
        return;
    };
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let admit = {
        #[cfg(any(target_os = "ios", target_os = "android", test))]
        let mut nav = lock_or_recover(&state.navigation_lock);
        #[cfg(not(any(target_os = "ios", target_os = "android", test)))]
        let nav = lock_or_recover(&state.navigation_lock);
        if nav.is_android_seq_fenced(load_seq)
            || nav.is_android_seq_errored(load_seq)
            || is_launcher_dispatch_fenced(&nav, &committed_url)
            || nav
                .committed
                .last_committed_android_load_seq
                .is_some_and(|last| load_seq <= last)
        {
            false
        } else {
            let candidate = match nav.pending.as_ref() {
                Some(pending) => match &pending.phase {
                    PendingNavPhase::AndroidStartedUnproven {
                        load_seq: started_seq,
                        started_url,
                    } => {
                        if load_seq < *started_seq {
                            false
                        } else if load_seq == *started_seq {
                            let reverted = nav.committed.url.as_ref().is_some_and(|committed| {
                                should_infer_url_revert(
                                    &pending.target_url,
                                    committed,
                                    &committed_url,
                                )
                            });
                            !reverted
                                && (pending_target_matches_url(
                                    state.inner(),
                                    pending,
                                    &committed_url,
                                    nav.committed.url.as_ref(),
                                ) || (pending.launcher_dispatch_marker.is_none()
                                    && !is_loopback_launcher_url(
                                        state.inner(),
                                        &pending.target_url,
                                    )
                                    && same_url_ignoring_token_and_fragment(
                                        &committed_url,
                                        started_url,
                                    )))
                        } else {
                            nav.android_active_load.as_ref().is_some_and(|active| {
                                active.load_seq == load_seq
                                    && android_active_load_matches_url(
                                        state.inner(),
                                        active,
                                        &committed_url,
                                    )
                            })
                        }
                    }
                    PendingNavPhase::Dispatched => {
                        // A pending dispatch must observe its own matching start
                        // before committing; only a distinct superseding started
                        // load may commit while the pending dispatch is unstarted.
                        nav.android_active_load.as_ref().is_some_and(|active| {
                            active.load_seq == load_seq
                                && android_active_load_matches_url(
                                    state.inner(),
                                    active,
                                    &committed_url,
                                )
                                && !pending_load_matches_url(
                                    state.inner(),
                                    pending,
                                    &committed_url,
                                    nav.committed.url.as_ref(),
                                )
                        })
                    }
                },
                None => nav.android_active_load.as_ref().is_some_and(|active| {
                    active.load_seq == load_seq
                        && android_active_load_matches_url(state.inner(), active, &committed_url)
                }),
            };
            #[cfg(any(target_os = "ios", target_os = "android", test))]
            if candidate
                && callback_matches_stopping_dispatch(state.inner(), &nav, load_seq, &committed_url)
            {
                if let Some(attempt) = nav.stopping_dispatch.as_mut() {
                    if !attempt.observed_terminal_error {
                        attempt.observed_commit = Some((load_seq, committed_url.clone()));
                    }
                }
                false
            } else {
                candidate
            }
            #[cfg(not(any(target_os = "ios", target_os = "android", test)))]
            {
                candidate
            }
        }
    };
    if !admit {
        return;
    }
    crate::commit_navigation(app, state.inner(), &committed_url, Some(load_seq));
}

/// Handle Android `WebViewClient.onPageFinished` before Wry's page-load
/// callback runs.
///
/// Rejects stale, errored, unmatched, or already-committed `load_seq` values
/// and delayed outgoing finishes so a late finish from a departing or failed
/// load never proves arrival at the pending target or double-bumps
/// `committed_gen`.
pub fn on_android_page_finished<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    load_seq: u64,
    url: &str,
) {
    if load_seq == 0 {
        return;
    }
    let Ok(finished_url) = url::Url::parse(url) else {
        return;
    };
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };

    enum Action {
        Ignore,
        Commit,
        FailPending(u64),
    }

    let action = {
        #[cfg(any(target_os = "ios", target_os = "android", test))]
        let mut nav = lock_or_recover(&state.navigation_lock);
        #[cfg(not(any(target_os = "ios", target_os = "android", test)))]
        let nav = lock_or_recover(&state.navigation_lock);
        if nav.is_android_seq_fenced(load_seq)
            || nav.is_android_seq_errored(load_seq)
            || is_launcher_dispatch_fenced(&nav, &finished_url)
            || nav
                .committed
                .last_committed_android_load_seq
                .is_some_and(|last| load_seq <= last)
        {
            Action::Ignore
        } else {
            let candidate = match nav.pending.as_ref() {
                Some(pending) => match &pending.phase {
                    PendingNavPhase::AndroidStartedUnproven {
                        load_seq: started_seq,
                        started_url,
                    } => {
                        if load_seq < *started_seq {
                            Action::Ignore
                        } else if load_seq == *started_seq {
                            if nav.committed.url.as_ref().is_some_and(|committed| {
                                should_infer_url_revert(
                                    &pending.target_url,
                                    committed,
                                    &finished_url,
                                )
                            }) {
                                Action::Ignore
                            } else if pending_target_matches_url(
                                state.inner(),
                                pending,
                                &finished_url,
                                nav.committed.url.as_ref(),
                            ) || (pending.launcher_dispatch_marker.is_none()
                                && !is_loopback_launcher_url(state.inner(), &pending.target_url)
                                && same_url_ignoring_token_and_fragment(&finished_url, started_url))
                            {
                                Action::Commit
                            } else {
                                Action::Ignore
                            }
                        } else if nav.android_active_load.as_ref().is_some_and(|active| {
                            active.load_seq == load_seq
                                && android_active_load_matches_url(
                                    state.inner(),
                                    active,
                                    &finished_url,
                                )
                        }) {
                            Action::Commit
                        } else {
                            Action::Ignore
                        }
                    }
                    PendingNavPhase::Dispatched => {
                        if nav.committed.url.as_ref().is_some_and(|committed| {
                            should_infer_url_revert(&pending.target_url, committed, &finished_url)
                        }) {
                            Action::FailPending(pending.dispatch_id)
                        } else if nav.android_active_load.as_ref().is_some_and(|active| {
                            active.load_seq == load_seq
                                && android_active_load_matches_url(
                                    state.inner(),
                                    active,
                                    &finished_url,
                                )
                                && !pending_load_matches_url(
                                    state.inner(),
                                    pending,
                                    &finished_url,
                                    nav.committed.url.as_ref(),
                                )
                        }) {
                            Action::Commit
                        } else {
                            Action::Ignore
                        }
                    }
                },
                None => {
                    if nav.android_active_load.as_ref().is_some_and(|active| {
                        active.load_seq == load_seq
                            && android_active_load_matches_url(state.inner(), active, &finished_url)
                    }) {
                        Action::Commit
                    } else {
                        Action::Ignore
                    }
                }
            };
            #[cfg(any(target_os = "ios", target_os = "android", test))]
            if matches!(candidate, Action::Commit)
                && callback_matches_stopping_dispatch(state.inner(), &nav, load_seq, &finished_url)
            {
                if let Some(attempt) = nav.stopping_dispatch.as_mut() {
                    if !attempt.observed_terminal_error {
                        attempt
                            .observed_commit
                            .get_or_insert((load_seq, finished_url.clone()));
                    }
                }
                Action::Ignore
            } else {
                candidate
            }
            #[cfg(not(any(target_os = "ios", target_os = "android", test)))]
            {
                candidate
            }
        }
    };

    match action {
        Action::Ignore => {}
        Action::Commit => {
            crate::commit_navigation(app, state.inner(), &finished_url, Some(load_seq));
        }
        Action::FailPending(dispatch_id) => {
            crate::fail_pending_navigation(app, state.inner(), dispatch_id);
        }
    }
}

/// Handle Android `WebViewClient.onReceivedError` for the main frame.
///
/// Immediately retires the errored `load_seq` (and any matching launcher
/// dispatch marker) even while Wry is retrying `ERROR_CONNECT`, so a synthetic
/// finish of the failed attempt or an identical-marker retry can never prove
/// replacement. Rejects errors whose URL does not match the active or pending
/// load. Overlapping starts with indistinguishable URLs await stop proof.
/// Retains `pending` and `pending.recovery_ops` while `retrying` is true,
/// records terminal errors arriving during a stop attempt for reconciliation,
/// and fails the matching pending navigation when `retrying` is false.
pub fn on_android_main_frame_error<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    load_seq: u64,
    url: Option<&str>,
    error_code: i32,
    retrying: bool,
) {
    tracing::debug!(
        load_seq,
        error_code,
        retrying,
        "Android main-frame error observed"
    );
    if load_seq == 0 {
        return;
    }
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let parsed_url = match url {
        Some(raw) => match url::Url::parse(raw) {
            Ok(parsed) => Some(parsed),
            Err(_) => return,
        },
        None => None,
    };
    let failed_dispatch = {
        let mut nav = lock_or_recover(&state.navigation_lock);
        if nav.is_android_seq_fenced(load_seq)
            || nav
                .committed
                .last_committed_android_load_seq
                .is_some_and(|last| load_seq <= last)
        {
            return;
        }
        let active = nav.android_active_load.as_ref().filter(|active| {
            active.load_seq == load_seq
                && parsed_url.as_ref().is_none_or(|url| {
                    same_url_ignoring_token_and_fragment(url, &active.started_url)
                })
        });
        if active.is_some_and(|load| load.ambiguous_error) {
            // Even a callback labeled with the newest sequence cannot
            // identify which equal-URL start failed. Await a proven stop.
            nav.record_errored_android_load_seq(load_seq);
            return;
        }
        let matches_active = active.is_some();
        let matched_pending = nav.pending.as_ref().and_then(|pending| {
            let marked = parsed_url
                .as_ref()
                .is_some_and(|url| marked_launcher_load(pending, url));
            let matches = match &pending.phase {
                PendingNavPhase::AndroidStartedUnproven {
                    load_seq: started_seq,
                    started_url,
                } => {
                    (load_seq == *started_seq
                        && parsed_url.as_ref().is_none_or(|url| {
                            same_url_ignoring_token_and_fragment(url, started_url)
                        }))
                        || (marked && load_seq >= *started_seq)
                }
                PendingNavPhase::Dispatched => marked,
            };
            matches.then(|| {
                (
                    pending.dispatch_id,
                    pending.expired,
                    pending.launcher_dispatch_marker.clone(),
                )
            })
        });

        // Reject unrelated URL errors without tainting an active or pending load.
        if !matches_active && matched_pending.is_none() {
            return;
        }

        nav.record_errored_android_load_seq(load_seq);
        if let Some(marker) = matched_pending
            .as_ref()
            .and_then(|(_, _, marker)| marker.clone())
            .or_else(|| parsed_url.as_ref().and_then(launcher_dispatch_marker))
        {
            nav.fence_launcher_dispatch_marker(marker);
        }
        if matches_active {
            nav.android_active_load = None;
        }
        // Preserve the exact started sequence for a terminal error after
        // ERROR_CONNECT. Its synthetic completions are already fenced.
        if retrying {
            return;
        }
        let Some((dispatch_id, expired, _)) = matched_pending else {
            return;
        };
        #[cfg(any(target_os = "ios", target_os = "android", test))]
        if let Some(attempt) = nav.stopping_dispatch.as_mut() {
            if attempt.dispatch_id == dispatch_id || attempt.associated_seq == Some(load_seq) {
                attempt.observed_terminal_error = true;
                attempt.observed_commit = None;
                return;
            }
        }
        Some((dispatch_id, expired))
    };
    if let Some((dispatch_id, expired)) = failed_dispatch {
        crate::fail_pending_navigation_with_timeout(app, state.inner(), dispatch_id, expired);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigStore;

    fn test_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        (dir, Arc::new(AppState::with_store(store)))
    }

    #[test]
    fn same_url_ignoring_fragment_preserves_query_and_ignores_fragment() {
        let a: url::Url = "https://box.example/app?w=1#top".parse().unwrap();
        let b: url::Url = "https://box.example/app?w=1#bottom".parse().unwrap();
        let c: url::Url = "https://box.example/app?w=2#top".parse().unwrap();
        let d: url::Url = "https://box.example/app".parse().unwrap();
        assert!(same_url_ignoring_fragment(&a, &b));
        assert!(!same_url_ignoring_fragment(&a, &c));
        assert!(!same_url_ignoring_fragment(&a, &d));

        // Equal-target reload must never infer URL revert; ?w= switch does when
        // observed URL reverts to outgoing page.
        assert!(!should_infer_url_revert(&b, &a, &a));
        assert!(!should_infer_url_revert(&c, &a, &c));
        assert!(should_infer_url_revert(&c, &a, &a));
    }

    #[test]
    fn is_older_than_0_140_parses_release_and_prerelease_versions() {
        assert_eq!(is_older_than_0_140(Some("0.139.0")), Some(true));
        assert_eq!(is_older_than_0_140(Some("0.139.9-rc1")), Some(true));
        assert_eq!(is_older_than_0_140(Some("0.140.0")), Some(false));
        assert_eq!(is_older_than_0_140(Some("0.140.0-rc0")), Some(false));
        assert_eq!(is_older_than_0_140(Some("1.0.0")), Some(false));
        assert_eq!(is_older_than_0_140(Some("")), None);
        assert_eq!(is_older_than_0_140(None), None);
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
            ClosePreflightFinalizeDetail::resume("op".into(), "req".into(), "doc".into()),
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
    fn finalized_short_lease_disarmed_defaults_false_and_commit_gate_refuses() {
        let omitted: ClosePreflightFinalized = serde_json::from_value(serde_json::json!({
            "operationId": "op-1",
            "requestId": "req-1",
            "documentId": "doc-1",
            "status": "frozen_ok",
        }))
        .unwrap();
        assert!(!omitted.short_lease_disarmed);
        assert!(!omitted.is_ready_for_commit());

        let explicit_false: ClosePreflightFinalized = serde_json::from_value(serde_json::json!({
            "operationId": "op-1",
            "requestId": "req-1",
            "documentId": "doc-1",
            "status": "frozen_ok",
            "shortLeaseDisarmed": false,
        }))
        .unwrap();
        assert!(!explicit_false.short_lease_disarmed);

        let now = Instant::now();
        let unready = PreparedMobileCommit {
            operation_id: "op-1".into(),
            request_id: "req-1".into(),
            document_id: "doc-1".into(),
            committed_gen: 1,
            native_incarnation: 1,
            short_lease_disarmed: false,
            status: FinalizeStatus::FrozenOk,
            backstop_commit_deadline: now + Duration::from_secs(10),
            verified_targets: Vec::new(),
        };
        assert_eq!(
            verify_mobile_commit_gate(&unready, now),
            Err("short_lease_not_disarmed")
        );

        let expired = PreparedMobileCommit {
            short_lease_disarmed: true,
            backstop_commit_deadline: now,
            ..unready.clone()
        };
        assert_eq!(
            verify_mobile_commit_gate(&expired, now),
            Err("commit_deadline_expired")
        );

        let ready = PreparedMobileCommit {
            short_lease_disarmed: true,
            backstop_commit_deadline: now + Duration::from_secs(10),
            ..unready
        };
        assert_eq!(verify_mobile_commit_gate(&ready, now), Ok(()));
    }

    #[test]
    fn back_request_guard_drop_resets_both_draining_and_prompting_without_touching_newer() {
        let (_dir, state) = test_state();
        let platform = Arc::new(crate::platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&platform) as _);

        // Draining reset on drop.
        {
            lock_or_recover(&state.back_request).phase = BackRequestPhase::Draining {
                request_id: 1,
                page_generation: 5,
            };
            let _guard = BackRequestGuard::new(Arc::clone(&state), 1, 5);
        }
        assert!(matches!(
            lock_or_recover(&state.back_request).phase,
            BackRequestPhase::Idle
        ));

        // Prompting reset + platform dismiss on drop when not disarmed.
        {
            let (tx, _rx) = oneshot::channel();
            lock_or_recover(&state.back_request).phase = BackRequestPhase::Prompting {
                request_id: 2,
                page_generation: 5,
                reply_tx: Some(tx),
            };
            let _guard = BackRequestGuard::new(Arc::clone(&state), 2, 5);
        }
        assert!(matches!(
            lock_or_recover(&state.back_request).phase,
            BackRequestPhase::Idle
        ));
        assert_eq!(*platform.dismissed_back_confirms.lock().unwrap(), vec![2]);

        // Guard for older request_id must never clear a newer Prompting slot.
        {
            let (tx, _rx) = oneshot::channel();
            lock_or_recover(&state.back_request).phase = BackRequestPhase::Prompting {
                request_id: 3,
                page_generation: 6,
                reply_tx: Some(tx),
            };
            let _stale_guard = BackRequestGuard::new(Arc::clone(&state), 2, 5);
        }
        assert!(matches!(
            lock_or_recover(&state.back_request).phase,
            BackRequestPhase::Prompting {
                request_id: 3,
                page_generation: 6,
                ..
            }
        ));
    }

    #[test]
    fn close_preflight_register_only_advances_acknowledged_generation_on_explicit_ack() {
        let (_dir, state) = test_state();
        let url: url::Url = "https://box.example/app?w=1".parse().unwrap();
        state.set_committed_url_for_test(Some(url));
        let committed_gen = state.committed_gen();
        *lock_or_recover(&state.main_transport_state) = Some(PageTransportState {
            committed_gen,
            navigation_epoch: state.navigation_epoch(),
            origin: "https://box.example".into(),
            target: PageTransportTarget::Direct {
                devserver_id: "dev-1".into(),
            },
            proxy_generation: 1,
            ingress_instance: None,
            ready_replacement_generation: 2,
            acknowledged_generation: 0,
            latest_ready_sequence: Some((2, 11)),
            js_listener_ready: false,
            pending_ready_clear: false,
        });

        let reg = close_preflight_register_impl(&state, "doc-1".into(), 1, true, None).unwrap();
        assert_eq!(
            reg,
            PageBridgeRegistration {
                replacement_generation: 2,
                latest_ready_sequence: Some(11),
            }
        );
        {
            let transport = lock_or_recover(&state.main_transport_state);
            let st = transport.as_ref().unwrap();
            assert!(st.js_listener_ready);
            assert_eq!(st.acknowledged_generation, 0);
        }

        let acked =
            close_preflight_register_impl(&state, "doc-1".into(), 1, true, Some(2)).unwrap();
        assert_eq!(acked.replacement_generation, 2);
        assert_eq!(
            lock_or_recover(&state.main_transport_state)
                .as_ref()
                .unwrap()
                .acknowledged_generation,
            2
        );

        // A ready sequence tagged with an older replacement generation is suppressed.
        lock_or_recover(&state.main_transport_state)
            .as_mut()
            .unwrap()
            .latest_ready_sequence = Some((1, 11));
        let stale_seq = apply_recovery_listener_registration(&state, committed_gen, None);
        assert_eq!(
            stale_seq,
            PageBridgeRegistration {
                replacement_generation: 2,
                latest_ready_sequence: None,
            }
        );
    }

    #[test]
    fn android_buffered_boot_ipc_replays_on_commit_and_symmetric_load_seq_prevents_double_bump() {
        let (_dir, state) = test_state();
        let target: url::Url = "https://box.example/app?w=1".parse().unwrap();
        state.devservers.set(
            "dev-1".into(),
            crate::devserver::direct_conn("https://box.example", "tok").unwrap(),
        );
        let staged = stage_pending_navigation_core(
            &state,
            target.clone(),
            NavigationClaim::Force,
            StagedNavigationMeta {
                target_last_remote_origin: Some(("https://box.example".into(), "dev-1".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(staged.committed_gen, 0);

        apply_android_page_started_core(&state, 7, target.clone());

        // Boot IPC arriving between onPageStarted and commit is buffered.
        assert_eq!(
            record_native_vocabulary(&state, None),
            DocumentSupport::Unregistered
        );

        let first = apply_commit_navigation_core(&state, &target, Some(7));
        assert!(first.committed);
        assert_eq!(first.committed_gen, 1);
        assert_eq!(
            state.document_support_snapshot(),
            (1, DocumentSupport::LegacyBootIpc)
        );

        // Late duplicate and older stale load_seq commits are ignored.
        let dup = apply_commit_navigation_core(&state, &target, Some(7));
        assert!(!dup.committed);
        let stale = apply_commit_navigation_core(&state, &target, Some(6));
        assert!(!stale.committed);
        assert_eq!(state.committed_gen(), 1);
    }

    #[test]
    fn android_organic_reload_buffers_boot_ipc_without_tainting_outgoing_and_replays_once() {
        let (_dir, state) = test_state();
        let page: url::Url = "https://box.example/app?w=1".parse().unwrap();
        state.devservers.set(
            "dev-1".into(),
            crate::devserver::direct_conn("https://box.example", "tok").unwrap(),
        );
        state.set_committed_url_for_test(Some(page.clone()));
        state
            .set_committed_last_remote_origin(Some(("https://box.example".into(), "dev-1".into())));
        close_preflight_register_impl(&state, "doc-old".into(), 1, true, None).unwrap();
        let gen_before = state.committed_gen();

        // Organic reload (no pending ticket): onPageStarted opens a per-load
        // buffer so early boot IPC never taints the outgoing document.
        assert!(!state.has_pending_navigation());
        apply_android_page_started_core(&state, 10, page.clone());
        let reg = close_preflight_register_impl(&state, "doc-new".into(), 1, true, None).unwrap();
        assert_eq!(
            reg,
            PageBridgeRegistration {
                replacement_generation: 0,
                latest_ready_sequence: None,
            }
        );
        assert_eq!(
            state.document_support_snapshot(),
            (
                gen_before,
                DocumentSupport::Registered {
                    document_id: "doc-old".into(),
                    protocol_version: 1,
                }
            ),
            "organic reload boot IPC must not mutate outgoing document_support before commit"
        );

        // Committing load 10 advances committed_gen and replays the buffered
        // registration once onto the newly committed document.
        let committed = apply_commit_navigation_core(&state, &page, Some(10));
        assert!(committed.committed && !committed.off_list);
        assert_eq!(committed.committed_gen, gen_before + 1);
        assert_eq!(
            state.document_support_snapshot(),
            (
                gen_before + 1,
                DocumentSupport::Registered {
                    document_id: "doc-new".into(),
                    protocol_version: 1,
                }
            )
        );
        assert!(
            lock_or_recover(&state.navigation_lock)
                .android_active_load
                .is_none(),
            "buffered boot IPC must be drained after replaying once"
        );
    }

    #[tokio::test]
    async fn commit_navigation_immediately_retires_active_preflight_and_finalize_waiters() {
        let (_dir, state) = test_state();
        let initial_url: url::Url = "https://box.example/app?w=1".parse().unwrap();
        let next_url: url::Url = "https://box.example/app?w=2".parse().unwrap();
        state.devservers.set(
            "dev-1".into(),
            crate::devserver::direct_conn("https://box.example", "tok").unwrap(),
        );
        state.set_committed_url_for_test(Some(initial_url));
        let (inc, committed_gen) = {
            let nav = lock_or_recover(&state.navigation_lock);
            (nav.native_incarnation, nav.committed.committed_gen)
        };

        let mut report_waiter = state.close_preflight.begin_preflight_waiter(
            inc,
            committed_gen,
            Some("doc-1".into()),
            ClosePreflightMode::Interactive,
        );
        let mut finalize_waiter = state.close_preflight.begin_finalize_waiter(
            inc,
            committed_gen,
            "op-1".into(),
            "doc-1".into(),
        );

        let committed = apply_commit_navigation_core(&state, &next_url, None);
        assert!(committed.committed);

        let ack = tokio::time::timeout(Duration::from_millis(200), &mut report_waiter.ack_rx)
            .await
            .expect("commit navigation must immediately retire pending report ack waiter")
            .expect("ack channel must deliver explicit abort");
        assert_eq!(ack, Err(WaiterAbort::NavigationChanged));

        let done = tokio::time::timeout(Duration::from_millis(200), &mut report_waiter.done_rx)
            .await
            .expect("commit navigation must immediately retire pending report done waiter")
            .expect("done channel must deliver explicit abort");
        assert_eq!(done, Err(WaiterAbort::NavigationChanged));

        let fin = tokio::time::timeout(Duration::from_millis(200), &mut finalize_waiter.rx)
            .await
            .expect("commit navigation must immediately retire pending finalize waiter")
            .expect("finalize channel must deliver explicit abort");
        assert_eq!(fin, Err(WaiterAbort::NavigationChanged));
    }

    /// A stopped load can still report a main-frame error after its departure
    /// expired. The expiry fences that load, so its late terminal error does
    /// not fail the next departure to the same page.
    #[tokio::test]
    async fn a_late_terminal_error_from_an_expired_load_does_not_fail_the_next_departure_to_its_page(
    ) {
        let (_dir, state) = test_state();
        let page: url::Url = "https://box.example/app?w=1".parse().unwrap();
        let target: url::Url = "https://box.example/app?w=2".parse().unwrap();
        state.devservers.set(
            "dev-1".into(),
            crate::devserver::direct_conn("https://box.example", "tok").unwrap(),
        );
        state.set_committed_url_for_test(Some(page.clone()));
        let meta = || StagedNavigationMeta {
            target_last_remote_origin: Some(("https://box.example".into(), "dev-1".into())),
            ..Default::default()
        };
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let expired =
            stage_pending_navigation_core(&state, target.clone(), NavigationClaim::Force, meta())
                .unwrap();
        apply_android_page_started_core(&state, 5, target.clone());
        assert!(
            apply_fail_pending_navigation_core(app.handle(), &state, expired.dispatch_id, true)
                .matched,
            "fixture: the departure did not expire"
        );

        let next =
            stage_pending_navigation_core(&state, target.clone(), NavigationClaim::Force, meta())
                .unwrap();
        on_android_main_frame_error(app.handle(), 5, Some(target.as_str()), -6, false);

        assert_eq!(
            lock_or_recover(&state.navigation_lock)
                .pending
                .as_ref()
                .map(|pending| pending.dispatch_id),
            Some(next.dispatch_id),
            "the expired load's late error failed the next departure"
        );
        assert_eq!(state.committed_url(), Some(page));
    }
}
