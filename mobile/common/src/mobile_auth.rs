//! The single-webview auth surface: the OAuth callback the authentication
//! session captures, the devserver open that navigates the one webview, and
//! the app-lifecycle observer that pauses roster polling.
//!
//! The desktop answers its OAuth callback on a loopback listener and opens
//! each devserver tenant in a window of its own. This module carries the
//! mobile shape: `/mobile/authorize` (`mobile.account` scope) runs in a
//! platform browser session, which intercepts the
//! `chan://auth/callback` navigation in-process, and the captured query
//! settles through [`crate::auth`] (`POST /mobile/authorize/redeem`, with
//! unkept tokens self-revoked via `DELETE /mobile/v1/token`). Opening a
//! rostered devserver mints the window record, reinstalls the gateway
//! session cookies (each install returns only after the cookie store
//! confirms), and navigates the single webview to the tenant URL;
//! back-to-Computers navigates it home.
//!
//! The HTTP bridge callbacks that open devservers carry no app handle, so app
//! boot setup stashes one here (`stash_mobile_app_handle`); opens
//! refuse until setup completes. Roster polling pauses while the app is
//! backgrounded through a platform lifecycle observer registered during
//! app boot setup; the OS would freeze
//! the timers anyway, and the foreground transition resyncs immediately
//! instead of waiting out the poll period.

use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use tauri::Manager;

use crate::gateway::GatewayAttempt;

const RECOVERY_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long one recovery attempt waits on its gateway's tunnel refresh
/// before reporting a retry; the refresh itself keeps running.
#[cfg(not(test))]
const REFRESH_WAIT: Duration = Duration::from_secs(12);
#[cfg(test)]
const REFRESH_WAIT: Duration = Duration::from_millis(300);
const RECOVERY_COMMAND_COOLDOWN: Duration = Duration::from_secs(30);
const LISTENER_RESTART_COOLDOWN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProxyProof {
    Proved,
    Restart,
    Unknown,
}

fn classify_proxy_probe(proof: &std::io::Result<bool>) -> ProxyProof {
    match proof {
        Ok(true) => ProxyProof::Proved,
        Ok(false) => ProxyProof::Restart,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Other
            ) =>
        {
            ProxyProof::Unknown
        }
        Err(_) => ProxyProof::Restart,
    }
}

#[derive(Default)]
pub(crate) struct ProxyTimeoutTracker {
    count: u8,
    last: Option<std::time::Instant>,
}

impl ProxyTimeoutTracker {
    fn observe(&mut self, proof: &std::io::Result<bool>, now: std::time::Instant) -> bool {
        if matches!(proof, Err(error) if error.kind() == std::io::ErrorKind::TimedOut) {
            if self
                .last
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
            {
                self.count = self.count.saturating_add(1);
                self.last = Some(now);
            }
            if self.count >= 3 {
                *self = Self::default();
                return true;
            }
        } else {
            *self = Self::default();
        }
        false
    }
}

#[derive(Clone, Copy)]
enum RecoveryPhase {
    Connecting,
    Retrying,
    ListenersReady,
    Ready,
}

impl RecoveryPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Retrying => "retrying",
            Self::ListenersReady => "listeners-ready",
            Self::Ready => "ready",
        }
    }
}

#[derive(Clone, Copy)]
enum RecoveryImpact<'a> {
    Gateway {
        id: &'a str,
        origin: Option<&'a str>,
    },
    DirectRemote {
        id: &'a str,
        origin: &'a str,
    },
    Listeners {
        proxy: bool,
        embedded: bool,
    },
    CurrentPage,
}

#[derive(Clone)]
enum OwnedRecoveryImpact {
    Gateway { id: String, origin: Option<String> },
    DirectRemote { id: String, origin: String },
    CurrentPage,
}

impl OwnedRecoveryImpact {
    fn as_ref(&self) -> RecoveryImpact<'_> {
        match self {
            Self::Gateway { id, origin } => RecoveryImpact::Gateway {
                id: id.as_str(),
                origin: origin.as_deref(),
            },
            Self::DirectRemote { id, origin } => RecoveryImpact::DirectRemote {
                id: id.as_str(),
                origin: origin.as_str(),
            },
            Self::CurrentPage => RecoveryImpact::CurrentPage,
        }
    }
}

#[derive(Clone, Copy)]
struct GatewayEventFence<'a> {
    epoch: u64,
    suspend_epoch: u64,
    cancel: &'a CancellationToken,
}

#[derive(Clone, Copy)]
enum RecoveryEventFence<'a> {
    Gateway(GatewayEventFence<'a>),
    Foreground {
        epoch: Option<u64>,
        suspend_epoch: u64,
    },
    SuspendEpoch(u64),
}

fn fence_is_current(state: &crate::AppState, fence: RecoveryEventFence<'_>) -> bool {
    match fence {
        RecoveryEventFence::Gateway(fence) => {
            !fence.cancel.is_cancelled()
                && !state
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire)
                && state
                    .suspend_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    == fence.suspend_epoch
                && state
                    .gateway_manager
                    .fabric
                    .get()
                    .is_none_or(|fabric| fabric.resume_ticket() == fence.epoch)
        }
        RecoveryEventFence::Foreground {
            epoch,
            suspend_epoch,
        } => {
            !state
                .mobile_suspended
                .load(std::sync::atomic::Ordering::Acquire)
                && state
                    .suspend_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    == suspend_epoch
                && match (state.gateway_manager.fabric.get(), epoch) {
                    (Some(fabric), Some(epoch)) => fabric.resume_ticket() == epoch,
                    _ => true,
                }
        }
        RecoveryEventFence::SuspendEpoch(suspend_epoch) => {
            state
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                == suspend_epoch
        }
    }
}

fn verified_gateway_origin_for_url(
    state: &crate::AppState,
    url: &url::Url,
) -> Option<(String, String)> {
    if !matches!(url.scheme(), "http" | "https") || !url.origin().is_tuple() {
        return None;
    }
    if crate::is_loopback_launcher_page(state, url) {
        return None;
    }
    let exact_origin = url.origin().ascii_serialization();
    let devserver_id = state
        .last_remote_origin_snapshot()
        .and_then(|(known, id)| (known == exact_origin).then_some(id))?;
    let (gateway_id, _, _) = crate::gateway::parse_synthesized_id(&devserver_id)?;
    Some((gateway_id, exact_origin))
}

fn verified_direct_origin_for_url(
    state: &crate::AppState,
    url: &url::Url,
) -> Option<(String, String)> {
    if !matches!(url.scheme(), "http" | "https") || !url.origin().is_tuple() {
        return None;
    }
    if crate::is_loopback_launcher_page(state, url) {
        return None;
    }
    let exact_origin = url.origin().ascii_serialization();
    let devserver_id = state
        .last_remote_origin_snapshot()
        .and_then(|(known, id)| (known == exact_origin).then_some(id))?;
    if crate::gateway::parse_synthesized_id(&devserver_id).is_some() {
        return None;
    }
    if state
        .devservers
        .get(&devserver_id)
        .is_some_and(|conn| conn.gateway.is_some())
    {
        return None;
    }
    Some((devserver_id, exact_origin))
}

enum CommittedRemoteTarget {
    Gateway { id: String, origin: String },
    DirectRemote { id: String, origin: String },
}

pub(crate) fn committed_gateway_id_for_main<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
) -> Option<String> {
    verified_current_gateway_origin(app, state).map(|(id, _)| id)
}

pub(crate) fn is_gateway_recovery_in_flight(state: &crate::AppState, gateway_id: &str) -> bool {
    if state
        .gateway_registration
        .lock()
        .unwrap()
        .is_some_and(|(epoch, _)| state.suspend_epoch.load(SeqCst) == epoch)
    {
        return true;
    }
    let jobs = state
        .recovery_jobs
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    jobs.get(gateway_id).is_some_and(|job| {
        !job.cancel.is_cancelled() && !job.finished.load(std::sync::atomic::Ordering::SeqCst)
    })
}

fn resolve_committed_remote_target<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
) -> Option<CommittedRemoteTarget> {
    let url = state.committed_url().or_else(|| {
        app.get_webview_window("main")
            .and_then(|window| window.url().ok())
    })?;
    if let Some((id, origin)) = verified_gateway_origin_for_url(state, &url) {
        return Some(CommittedRemoteTarget::Gateway { id, origin });
    }
    if let Some((id, origin)) = verified_direct_origin_for_url(state, &url) {
        return Some(CommittedRemoteTarget::DirectRemote { id, origin });
    }
    None
}

fn transport_matches_committed_target(
    st: &crate::state::PageTransportState,
    committed_gen: u64,
    target: &CommittedRemoteTarget,
) -> bool {
    st.committed_gen == committed_gen
        && match (target, &st.target) {
            (
                CommittedRemoteTarget::Gateway { id, origin },
                crate::state::PageTransportTarget::Gateway { gateway_id },
            ) => gateway_id == id && st.origin == *origin,
            (
                CommittedRemoteTarget::DirectRemote { id, origin },
                crate::state::PageTransportTarget::Direct { devserver_id },
            ) => devserver_id == id && st.origin == *origin,
            _ => false,
        }
}

fn verified_current_gateway_origin<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
) -> Option<(String, String)> {
    match resolve_committed_remote_target(app, state)? {
        CommittedRemoteTarget::Gateway { id, origin } => Some((id, origin)),
        CommittedRemoteTarget::DirectRemote { .. } => None,
    }
}

fn recovery_event(
    phase: RecoveryPhase,
    sequence: u64,
    impact: RecoveryImpact<'_>,
    affects_current_page: bool,
    error: Option<&str>,
    replaced: bool,
    replacement_generation: Option<u64>,
) -> serde_json::Value {
    let gateway_id = match impact {
        RecoveryImpact::Gateway { id, .. } => Some(id),
        RecoveryImpact::DirectRemote { .. }
        | RecoveryImpact::Listeners { .. }
        | RecoveryImpact::CurrentPage => None,
    };
    let rep_gen = if matches!(phase, RecoveryPhase::Ready) && replaced {
        replacement_generation
    } else {
        None
    };
    serde_json::json!({
        "phase": phase.as_str(),
        "sequence": sequence,
        "affectsCurrentPage": affects_current_page,
        "gatewayId": gateway_id,
        "error": error,
        "replaced": replaced,
        "replacementGeneration": rep_gen,
    })
}

#[cfg(test)]
fn take_injected_recovery_emit_error(state: &crate::AppState) -> bool {
    let key = std::ptr::from_ref(state) as usize;
    let mut map = INJECTED_RECOVERY_EMIT_FAILURES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(remaining) = map.get_mut(&key) {
        if *remaining > 0 {
            *remaining -= 1;
            if *remaining == 0 {
                map.remove(&key);
            }
            return true;
        }
    }
    false
}

#[cfg(test)]
static INJECTED_RECOVERY_EMIT_FAILURES: OnceLock<
    std::sync::Mutex<std::collections::HashMap<usize, usize>>,
> = OnceLock::new();

#[cfg(test)]
pub(crate) fn fail_next_recovery_emits_for_test(state: &crate::AppState, count: usize) {
    let key = std::ptr::from_ref(state) as usize;
    let mut map = INJECTED_RECOVERY_EMIT_FAILURES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if count == 0 {
        map.remove(&key);
    } else {
        map.insert(key, count);
    }
}

fn emit_recovery_event_payload<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    payload: serde_json::Value,
) -> tauri::Result<()> {
    #[cfg(test)]
    if take_injected_recovery_emit_error(state) {
        return Err(tauri::Error::Io(std::io::Error::other(
            "injected mobile-recovery-state emit failure",
        )));
    }
    let _ = state;
    tauri::Emitter::emit(app, "mobile-recovery-state", payload)
}

fn transport_matches_impact(
    st: &crate::state::PageTransportState,
    impact: RecoveryImpact<'_>,
    current_url: Option<&url::Url>,
) -> bool {
    match impact {
        RecoveryImpact::Gateway {
            id,
            origin: Some(target_origin),
        } => {
            matches!(
                &st.target,
                crate::state::PageTransportTarget::Gateway { gateway_id } if gateway_id == id
            ) && st.origin == target_origin
        }
        RecoveryImpact::DirectRemote {
            id,
            origin: target_origin,
        } => {
            matches!(
                &st.target,
                crate::state::PageTransportTarget::Direct { devserver_id } if devserver_id == id
            ) && st.origin == target_origin
        }
        RecoveryImpact::CurrentPage => current_url
            .and_then(crate::navigation::http_origin)
            .is_some_and(|origin| origin == st.origin),
        RecoveryImpact::Gateway { origin: None, .. } | RecoveryImpact::Listeners { .. } => false,
    }
}

struct RecoveryRetryPlan {
    committed_gen: u64,
    navigation_epoch: u64,
    replacement_generation: u64,
    impact: OwnedRecoveryImpact,
}

fn spawn_recovery_ready_retries<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<crate::AppState>,
    plan: RecoveryRetryPlan,
) {
    #[cfg(test)]
    const RETRY_DELAYS: [Duration; 3] = [
        Duration::from_millis(10),
        Duration::from_millis(25),
        Duration::from_millis(50),
    ];
    #[cfg(not(test))]
    const RETRY_DELAYS: [Duration; 3] = [
        Duration::from_millis(100),
        Duration::from_millis(250),
        Duration::from_millis(500),
    ];
    tauri::async_runtime::spawn(async move {
        for delay in RETRY_DELAYS {
            tokio::time::sleep(delay).await;
            let _owner = state
                .recovery_event_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if state
                .mobile_suspended
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return;
            }
            let (committed_gen, nav_epoch, document_support) = {
                let nav = state
                    .navigation_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                (
                    nav.committed.committed_gen,
                    nav.navigation_epoch,
                    nav.committed.document_support.clone(),
                )
            };
            if committed_gen != plan.committed_gen || nav_epoch != plan.navigation_epoch {
                return;
            }
            let mut transport = state
                .main_transport_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(st) = transport.as_mut() else {
                return;
            };
            if st.committed_gen != plan.committed_gen
                || st.ready_replacement_generation != plan.replacement_generation
                || st.acknowledged_generation >= plan.replacement_generation
            {
                return;
            }
            let sequence = state
                .recovery_event_sequence
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                + 1;
            st.latest_ready_sequence = Some((plan.replacement_generation, sequence));
            let payload = recovery_event(
                RecoveryPhase::Ready,
                sequence,
                plan.impact.as_ref(),
                true,
                None,
                true,
                Some(plan.replacement_generation),
            );
            #[cfg(test)]
            let tap_payload = payload.clone();
            match emit_recovery_event_payload(&app, &state, payload) {
                Ok(()) => {
                    // Advance acknowledged_generation strictly for positively
                    // identified LegacyBootIpc documents; Unregistered,
                    // ProtocolDeclared, Registered, and ConflictUnverified
                    // rely on explicit JS consumption ACKs.
                    if document_support == crate::close_preflight::DocumentSupport::LegacyBootIpc {
                        st.acknowledged_generation = st.ready_replacement_generation;
                    }
                    #[cfg(test)]
                    if let Some(tap) = &*state
                        .recovery_event_tap
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                    {
                        let _ = tap.send(tap_payload);
                    }
                    return;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "retrying mobile-recovery-state emit failed");
                }
            }
        }
    });
}

async fn emit_recovery_state<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    phase: RecoveryPhase,
    impact: RecoveryImpact<'_>,
    error: Option<&str>,
    replaced: bool,
    fence: Option<RecoveryEventFence<'_>>,
) {
    if let Some(fence) = fence {
        if !fence_is_current(state, fence) {
            return;
        }
    }
    let ticket_before = state.capture_navigation_ticket();
    let current_url = app
        .get_webview_window("main")
        .and_then(|window| window.url().ok());
    // Sample Fabric outside `recovery_event_lock` to preserve acyclic lock
    // ordering between transport state and event serialization.
    let sampled_proxy_gen = state
        .gateway_manager
        .fabric
        .get()
        .map_or(0, |fabric| fabric.proxy_listener_generation());
    let sampled_ingress_instance = match impact {
        RecoveryImpact::Gateway {
            id,
            origin: Some(target_origin),
        } => state
            .gateway_manager
            .fabric
            .get()
            .and_then(|fabric| fabric.target_ingress_instance(id, target_origin)),
        _ => None,
    };
    #[cfg(test)]
    {
        let barrier_key = match impact {
            RecoveryImpact::Gateway { id, .. } => id,
            RecoveryImpact::DirectRemote { id, .. } => id,
            RecoveryImpact::Listeners { .. } => "listeners",
            RecoveryImpact::CurrentPage => "current-page",
        };
        let barrier = state
            .event_lookup_barriers
            .lock()
            .unwrap()
            .remove(barrier_key);
        if let Some(barrier) = barrier {
            barrier.hit().await;
        }
    }
    let retry_plan = {
        // `window.url()` runs unlocked above. Holding this lock across event
        // delivery serializes with UI-thread `suspend_mobile` without deadlocking
        // because `tauri-runtime-wry` posts `eval_script` asynchronously off the
        // UI thread when its `tracing` feature is disabled.
        let _owner = state
            .recovery_event_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(fence) = fence {
            if !fence_is_current(state, fence) {
                return;
            }
        }
        let (committed_gen, nav_epoch, document_support) = {
            let nav = state
                .navigation_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (
                nav.committed.committed_gen,
                nav.navigation_epoch,
                nav.committed.document_support.clone(),
            )
        };
        let nav_changed = nav_epoch != ticket_before.navigation_epoch
            || committed_gen != ticket_before.page_generation;
        let affects_current_page = current_url.as_ref().is_some_and(|url| {
            let launcher = crate::is_loopback_launcher_page(state, url);
            let remote = crate::is_remote_devserver_page(state, url);
            match impact {
                RecoveryImpact::Gateway {
                    id,
                    origin: Some(target_origin),
                } => {
                    !nav_changed
                        && verified_gateway_origin_for_url(state, url).is_some_and(
                            |(gateway, origin)| gateway == id && origin == target_origin,
                        )
                }
                RecoveryImpact::Gateway { origin: None, .. } => false,
                RecoveryImpact::DirectRemote {
                    id,
                    origin: target_origin,
                } => {
                    !nav_changed
                        && verified_direct_origin_for_url(state, url)
                            .is_some_and(|(ds_id, origin)| ds_id == id && origin == target_origin)
                }
                RecoveryImpact::Listeners { proxy, embedded } => {
                    (proxy && (launcher || remote)) || (embedded && launcher)
                }
                RecoveryImpact::CurrentPage => launcher || remote,
            }
        });
        let sequence = state
            .recovery_event_sequence
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;

        let mut effective_replaced = replaced;
        let mut replacement_generation: Option<u64> = None;
        let mut retry_plan: Option<RecoveryRetryPlan> = None;

        if matches!(phase, RecoveryPhase::Ready) && affects_current_page {
            let mut transport = state
                .main_transport_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut matched_transport = false;
            if let Some(st) = transport.as_mut() {
                if st.committed_gen == committed_gen
                    && transport_matches_impact(st, impact, current_url.as_ref())
                {
                    matched_transport = true;
                    let mut transport_advanced = false;
                    if sampled_proxy_gen > st.proxy_generation {
                        st.proxy_generation = sampled_proxy_gen;
                        transport_advanced = true;
                    }
                    if let Some(new_inst) = sampled_ingress_instance {
                        match st.ingress_instance {
                            Some(old) if new_inst > old => {
                                st.ingress_instance = Some(new_inst);
                                transport_advanced = true;
                            }
                            None => {
                                st.ingress_instance = Some(new_inst);
                                if matches!(
                                    st.target,
                                    crate::state::PageTransportTarget::Gateway { .. }
                                ) {
                                    transport_advanced = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    if transport_advanced
                        || (replaced
                            && st.ready_replacement_generation == st.acknowledged_generation)
                    {
                        st.ready_replacement_generation =
                            st.ready_replacement_generation.saturating_add(1);
                        st.latest_ready_sequence = None;
                    }
                    let needs_redial = st.ready_replacement_generation > st.acknowledged_generation;
                    effective_replaced = replaced || needs_redial;
                    replacement_generation =
                        effective_replaced.then_some(st.ready_replacement_generation);
                    if effective_replaced {
                        st.latest_ready_sequence =
                            Some((st.ready_replacement_generation, sequence));
                    }
                }
            }
            let payload = recovery_event(
                phase,
                sequence,
                impact,
                affects_current_page,
                error,
                effective_replaced,
                replacement_generation,
            );
            #[cfg(test)]
            let tap_payload = payload.clone();
            match emit_recovery_event_payload(app, state, payload) {
                Ok(()) => {
                    if matched_transport {
                        if let Some(st) = transport.as_mut() {
                            st.pending_ready_clear = false;
                            // Advance acknowledged_generation strictly for positively
                            // identified LegacyBootIpc documents; every other support
                            // state stays unacknowledged until explicit JS ACK.
                            if effective_replaced
                                && document_support
                                    == crate::close_preflight::DocumentSupport::LegacyBootIpc
                            {
                                st.acknowledged_generation = st.ready_replacement_generation;
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "emitting mobile-recovery-state failed");
                    if matched_transport && effective_replaced {
                        if let Some(rep_gen) = replacement_generation {
                            let owned_impact = match impact {
                                RecoveryImpact::Gateway { id, origin } => {
                                    OwnedRecoveryImpact::Gateway {
                                        id: id.to_string(),
                                        origin: origin.map(str::to_string),
                                    }
                                }
                                RecoveryImpact::DirectRemote { id, origin } => {
                                    OwnedRecoveryImpact::DirectRemote {
                                        id: id.to_string(),
                                        origin: origin.to_string(),
                                    }
                                }
                                RecoveryImpact::CurrentPage | RecoveryImpact::Listeners { .. } => {
                                    OwnedRecoveryImpact::CurrentPage
                                }
                            };
                            retry_plan = Some(RecoveryRetryPlan {
                                committed_gen,
                                navigation_epoch: nav_epoch,
                                replacement_generation: rep_gen,
                                impact: owned_impact,
                            });
                        }
                    }
                }
            }
            #[cfg(test)]
            if let Some(tap) = &*state
                .recovery_event_tap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                let _ = tap.send(tap_payload);
            }
        } else {
            let payload = recovery_event(
                phase,
                sequence,
                impact,
                affects_current_page,
                error,
                effective_replaced,
                replacement_generation,
            );
            #[cfg(test)]
            let tap_payload = payload.clone();
            // The payload names a gateway and its error. A page it does not affect
            // ignores it, and must not learn of other gateways from it.
            if affects_current_page {
                if let Err(err) = emit_recovery_event_payload(app, state, payload) {
                    tracing::warn!(error = %err, "emitting mobile-recovery-state failed");
                }
            }
            #[cfg(test)]
            if let Some(tap) = &*state
                .recovery_event_tap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                let _ = tap.send(tap_payload);
            }
        }
        retry_plan
    };
    if let Some(plan) = retry_plan {
        if let Some(state_handle) = app.try_state::<Arc<crate::AppState>>() {
            spawn_recovery_ready_retries(app.clone(), Arc::clone(state_handle.inner()), plan);
        }
    }
}

/// React to a WireGuard transport reconcile on `gateway_id` that replaced the
/// ingress serving `"main"`'s currently committed remote page.
pub(crate) fn on_transport_reconciled<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    gateway_id: &str,
) {
    let Some(state_handle) = app.try_state::<Arc<crate::AppState>>() else {
        return;
    };
    let state = Arc::clone(state_handle.inner());
    let origin_hint = {
        let transport = state
            .main_transport_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        transport.as_ref().and_then(|st| match &st.target {
            crate::state::PageTransportTarget::Gateway { gateway_id: gid } if gid == gateway_id => {
                Some(st.origin.clone())
            }
            _ => None,
        })
    };
    let Some(origin_hint) = origin_hint else {
        return;
    };
    // Sample Fabric outside `recovery_event_lock` to keep lock ordering acyclic.
    let new_ingress = state
        .gateway_manager
        .fabric
        .get()
        .and_then(|fabric| fabric.target_ingress_instance(gateway_id, &origin_hint));
    let Some(new_ingress) = new_ingress else {
        return;
    };
    let should_emit = {
        let _events = state
            .recovery_event_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut transport = state
            .main_transport_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(st) = transport.as_mut() {
            let matches = matches!(
                &st.target,
                crate::state::PageTransportTarget::Gateway { gateway_id: gid } if gid == gateway_id
            ) && st.origin == origin_hint;
            if matches {
                let advanced = match st.ingress_instance {
                    Some(old) => new_ingress > old,
                    None => true,
                };
                if advanced {
                    st.ingress_instance = Some(new_ingress);
                    st.ready_replacement_generation =
                        st.ready_replacement_generation.saturating_add(1);
                    st.latest_ready_sequence = None;
                    let suspended = state
                        .mobile_suspended
                        .load(std::sync::atomic::Ordering::Acquire);
                    let suspend_epoch = state
                        .suspend_epoch
                        .load(std::sync::atomic::Ordering::Acquire);
                    (!suspended).then_some((st.origin.clone(), suspend_epoch))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some((origin, suspend_epoch)) = should_emit {
        let app_clone = app.clone();
        let gw_id = gateway_id.to_string();
        tauri::async_runtime::spawn(async move {
            emit_recovery_state(
                &app_clone,
                &state,
                RecoveryPhase::Ready,
                RecoveryImpact::Gateway {
                    id: &gw_id,
                    origin: Some(&origin),
                },
                None,
                false,
                Some(RecoveryEventFence::SuspendEpoch(suspend_epoch)),
            )
            .await;
        });
    }
}

pub(crate) type RecoveryAnswer = watch::Receiver<Option<Result<(), String>>>;

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) enum RecoveryScope {
    All,
    Gateway { id: String, origin: String },
    ListenersOnly(String),
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum RecoveryCommandOutcome {
    Recovered,
    TooSoon,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub(crate) struct RecoveryCommandResult {
    outcome: RecoveryCommandOutcome,
}

impl RecoveryCommandResult {
    fn recovered() -> Self {
        Self {
            outcome: RecoveryCommandOutcome::Recovered,
        }
    }

    fn too_soon() -> Self {
        Self {
            outcome: RecoveryCommandOutcome::TooSoon,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RecoveryInvocationAnswer {
    Result(Result<RecoveryCommandResult, String>),
    Superseded(String),
}

type RecoveryCommandAnswer = watch::Receiver<Option<RecoveryInvocationAnswer>>;

pub(crate) struct RecoveryInvocation {
    invocation_id: u64,
    superseded: Arc<std::sync::atomic::AtomicBool>,
    finished: Arc<OnceLock<std::time::Instant>>,
    answer: RecoveryCommandAnswer,
}

pub(crate) struct RecoveryJob {
    pub(crate) job_id: u64,
    pub(crate) generation: u64,
    pub(crate) suspend_epoch: u64,
    pub(crate) target_origin: Option<String>,
    pub(crate) cancel: CancellationToken,
    first: RecoveryAnswer,
    finished: Arc<std::sync::atomic::AtomicBool>,
}

struct StartedRecoveryJob {
    gateway_id: String,
    job_id: u64,
    epoch: u64,
    suspend_epoch: u64,
    cancel: CancellationToken,
    first: RecoveryAnswer,
}

enum StartRecoveryError {
    Superseded(String),
    Failed(String),
}

impl StartRecoveryError {
    #[cfg(test)]
    fn into_message(self) -> String {
        match self {
            Self::Superseded(msg) | Self::Failed(msg) => msg,
        }
    }
}

struct RecoveryWorker {
    id: String,
    job_id: u64,
    epoch: u64,
    suspend_epoch: u64,
    target_origin: Option<String>,
    cancel: CancellationToken,
    first: watch::Sender<Option<Result<(), String>>>,
}

struct OwnerClaimGuard<'a> {
    fabric: &'a crate::wireguard::Fabric,
    id: &'a str,
    owner: crate::wireguard::RefreshOwner,
}

impl Drop for OwnerClaimGuard<'_> {
    fn drop(&mut self) {
        self.fabric.release_owner_claims(self.id, self.owner);
    }
}

// Foreground sweeps can overlap within one epoch. Keep WebContent reloads
// deferred until the last sweep registers its workers or handles failure.
struct GatewayRegistration<'a> {
    state: &'a crate::AppState,
    epoch: u64,
}

impl<'a> GatewayRegistration<'a> {
    fn begin(state: &'a crate::AppState, epoch: u64) -> Self {
        let mut active = state.gateway_registration.lock().unwrap();
        match active.as_mut() {
            Some((current, count)) if *current == epoch => *count += 1,
            _ => *active = Some((epoch, 1)),
        }
        Self { state, epoch }
    }
}

impl Drop for GatewayRegistration<'_> {
    fn drop(&mut self) {
        let mut active = self.state.gateway_registration.lock().unwrap();
        let Some((epoch, count)) = active.as_mut() else {
            return;
        };
        if *epoch == self.epoch {
            *count -= 1;
            if *count == 0 {
                *active = None;
            }
        }
    }
}

enum ForegroundResumeInner {
    Complete(Vec<StartedRecoveryJob>),
    Superseded(String),
    RecoveryFailed(String),
}

/// The OAuth callback the mobile leg sends to `/mobile/authorize` as
/// `redirect_uri` and the authentication session intercepts. Exact value,
/// allowlisted on the gateway's mobile authorize flow with `mobile.account`
/// scope, PKCE, and `/mobile/authorize/redeem`.
pub const MOBILE_REDIRECT_URI: &str = "chan://auth/callback";

/// The callback scheme the authentication session watches for.
pub const MOBILE_CALLBACK_SCHEME: &str = "chan";

/// The query of a captured mobile callback URL, after pinning the URL to the
/// exact callback shape. Parsed-part equality, the way the gateway pins the
/// loopback form: a username, a port, or another host or path is a different
/// URL, not this callback. The query itself is untrusted input for the slot
/// classify; a missing one classifies as a mismatch there, never here.
pub fn mobile_callback_query(callback_url: &str) -> Result<String, String> {
    let url = url::Url::parse(callback_url)
        .map_err(|_| "the sign-in answer was not a URL".to_string())?;
    if url.scheme() != "chan" {
        return Err("the sign-in answer names another scheme".to_string());
    }
    if url.host_str() != Some("auth") {
        return Err("the sign-in answer names another host".to_string());
    }
    if url.path() != "/callback" {
        return Err("the sign-in answer names another path".to_string());
    }
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err("the sign-in answer carries authority this callback never has".to_string());
    }
    Ok(url.query().unwrap_or_default().to_string())
}

/// What the authentication session answered with: exactly one arm fires
/// per presentation. Shared so host tests drive the mapping the forwarder
/// runs on device.
pub enum MobileAuthOutcome {
    CallbackUrl(String),
    Cancelled,
    Failed(String),
}

/// Where a captured callback URL settles: the validated query, or a fail
/// carrying the reason. A URL that is not the callback fails the live slot
/// loudly instead of ignoring it: the sheet just vanished, and silence
/// would strand the user on a Connecting row.
pub enum MobileCallbackAction {
    Settle(String),
    Fail(String),
}

pub fn mobile_callback_action(callback_url: &str) -> MobileCallbackAction {
    match mobile_callback_query(callback_url) {
        Ok(query) => MobileCallbackAction::Settle(query),
        Err(error) => MobileCallbackAction::Fail(format!("sign-in failed in the browser: {error}")),
    }
}

/// Settle a session outcome through the exact desktop paths: a captured
/// callback settles or fails by shape, a dismissal fails as a browser
/// cancel, and any other failure fails with the system's words.
pub fn settle_mobile_outcome<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    gateway_id: &str,
    attempt: &Arc<GatewayAttempt>,
    outcome: MobileAuthOutcome,
) {
    match outcome {
        MobileAuthOutcome::CallbackUrl(url) => match mobile_callback_action(&url) {
            MobileCallbackAction::Settle(query) => {
                crate::auth::settle_mobile_query(app, gateway_id, attempt, &query);
            }
            MobileCallbackAction::Fail(message) => {
                crate::auth::fail_mobile_signin(app, gateway_id, attempt, message);
            }
        },
        MobileAuthOutcome::Cancelled => crate::auth::fail_mobile_signin(
            app,
            gateway_id,
            attempt,
            "sign-in was cancelled in the browser".to_string(),
        ),
        MobileAuthOutcome::Failed(message) => {
            crate::auth::fail_mobile_signin(app, gateway_id, attempt, message);
        }
    }
}

/// The app handle mobile boot setup stashes, before it builds `"main"`, for
/// the bridge-open path and the platform's navigation guard, which run
/// without one. Set once; an open before setup completes refuses instead of
/// navigating nowhere.
static MOBILE_APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Stash the app handle bridge opens navigate through. Idempotent: app boot
/// setup sets it once and any repeat call carries the same handle.
pub(crate) fn stash_mobile_app_handle(app: &tauri::AppHandle) {
    let _ = MOBILE_APP.set(app.clone());
}

pub(crate) fn mobile_app_handle() -> Option<tauri::AppHandle> {
    MOBILE_APP.get().cloned()
}

/// The live connection `id` names, for a mobile open: a gateway-backed one
/// navigates through its entry session, a direct one to the tenant URL its
/// window record carries the token for. The Open's navigation is fenced on
/// what this looked up, read before the Open awaits anything.
pub(crate) fn mobile_devserver_conn(
    state: &crate::AppState,
    id: &str,
) -> Result<
    (
        crate::devserver::DevserverConn,
        crate::wireguard::OpenedConnection,
    ),
    String,
> {
    let generation = state.native_policy_generation(id);
    let (conn, serial) = state
        .devservers
        .get_with_serial(id)
        .ok_or_else(|| "devserver is not connected".to_string())?;
    Ok((
        conn,
        crate::wireguard::OpenedConnection { serial, generation },
    ))
}

/// Build the navigation URL for a remote window on `"main"`, stamping the
/// boot query parameters (`w`, `h`, `client_name`, `kind`, `seed`, `start`,
/// `lib`, `pane`) expected by `workspace-app`.
pub(crate) fn mobile_window_target_url(
    state: &crate::AppState,
    base_url: &str,
    record: &chan_server::WindowRecord,
    holder: Option<&str>,
) -> Result<url::Url, String> {
    let mut parsed = url::Url::parse(base_url).map_err(|e| format!("devserver target URL: {e}"))?;
    if parsed.query_pairs().any(|(key, _)| key == "client_name") {
        let retained = parsed
            .query_pairs()
            .filter(|(key, _)| key != "client_name")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        parsed.set_query(None);
        if !retained.is_empty() {
            parsed.query_pairs_mut().extend_pairs(retained);
        }
    }
    if holder.is_some() {
        let name = state
            .store
            .lock()
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())?
            .client_session_name;
        if !name.is_empty() {
            parsed.query_pairs_mut().append_pair("client_name", &name);
        }
    }
    parsed.query_pairs_mut().append_pair("w", &record.window_id);
    if let Some(holder) = holder {
        parsed.query_pairs_mut().append_pair("h", holder);
    }
    match record.kind {
        chan_server::WindowKind::Terminal => {
            let kind = if record.control {
                "control"
            } else {
                "terminal"
            };
            parsed.query_pairs_mut().append_pair("kind", kind);
            if record.tmux.is_some() {
                parsed.query_pairs_mut().append_pair("seed", "0");
            }
        }
        chan_server::WindowKind::Workspace => {
            if record.start_terminal {
                parsed.query_pairs_mut().append_pair("start", "terminal");
            }
        }
    }
    if !record.library_id.is_empty() {
        parsed
            .query_pairs_mut()
            .append_pair("lib", &record.library_id);
        let pane = state
            .embedded()
            .and_then(|embedded| embedded.pane_color(&record.library_id))
            .or_else(|| {
                chan_server::DevserverFeedSource::pane_color(
                    &*state.devserver_feed,
                    &record.library_id,
                )
            });
        if let Some(color) = pane {
            parsed.query_pairs_mut().append_pair("pane", &color);
        }
    }
    Ok(parsed)
}

#[cfg(test)]
pub(crate) fn record_last_remote_origin(state: &crate::AppState, origin: &str, id: &str) {
    state.set_committed_last_remote_origin(Some((origin.to_string(), id.to_string())));
}

/// Prepared remote-window navigation ready to cross the UI-thread commit gate
/// after close-preflight commit prepare finishes.
pub(crate) struct PreparedRemoteNav {
    pub(crate) devserver_id: String,
    pub(crate) conn: crate::devserver::DevserverConn,
    pub(crate) url: url::Url,
    pub(crate) operation_epoch: Option<u64>,
    pub(crate) opened: crate::wireguard::OpenedConnection,
}

fn spawn_gateway_version_hint_probe(
    state: &Arc<crate::AppState>,
    conn: &crate::devserver::DevserverConn,
    tenant_prefix: &str,
) {
    if conn.gateway.is_none() {
        return;
    }
    let origin = crate::devserver::conn_base_origin(conn);
    if state.remote_origin_version(&origin).is_some() {
        return;
    }
    let state = Arc::clone(state);
    let conn = conn.clone();
    let prefix = tenant_prefix.to_string();
    tauri::async_runtime::spawn(async move {
        if let Some(version) =
            crate::devserver::fetch_gateway_build_info_version(&conn, &prefix).await
        {
            if state.devservers.entry_for_origin(&origin).is_some() {
                state.record_remote_origin_version(origin, version);
            }
        }
    });
}

/// Run the slow unfrozen prep to mint and open a new window on a connected
/// devserver without navigating yet.
pub(crate) async fn prepare_open_devserver<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    kind: chan_server::WindowKind,
    path: Option<String>,
    start_terminal: bool,
) -> Result<PreparedRemoteNav, String> {
    let (conn, opened) = mobile_devserver_conn(state, id)?;
    let epoch = conn
        .gateway
        .as_ref()
        .map(|gateway| gateway.begin_operation())
        .transpose()?
        .flatten();
    let record =
        crate::devserver::mint_library_window_with_start(&conn, kind, path, start_terminal).await?;
    if let Err(error) = crate::refresh_devserver_windows(state, id, &conn).await {
        tracing::warn!(devserver = %id, %error, "refreshing devserver windows after mint failed");
    }
    let target = crate::devserver::window_navigation_url(&conn, &record).await?;
    if let Some(gateway) = &conn.gateway {
        gateway.require_operation(epoch)?;
    }
    crate::devserver::install_gateway_webview_session(app, &conn, None)?;
    spawn_gateway_version_hint_probe(state, &conn, &record.prefix);
    let url =
        mobile_window_target_url(state, &target, &record, crate::serve::desktop_holder_tag())?;
    Ok(PreparedRemoteNav {
        devserver_id: id.to_string(),
        conn,
        url,
        operation_epoch: epoch,
        opened,
    })
}

/// Run the slow unfrozen prep to open an existing remote window record without
/// navigating yet.
pub(crate) async fn prepare_open_existing_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
    guard: Option<(u64, u64)>,
) -> Result<PreparedRemoteNav, String> {
    let recheck = || -> Result<(), String> {
        if let Some((generation, navigation_epoch)) = guard {
            crate::require_connect_generation(state, id, generation)?;
            if state.navigation_epoch() != navigation_epoch {
                return Err("a newer navigation superseded the reconnect".into());
            }
        }
        Ok(())
    };
    recheck()?;
    let (conn, opened) = mobile_devserver_conn(state, id)?;
    let epoch = conn
        .gateway
        .as_ref()
        .map(|gateway| gateway.begin_operation())
        .transpose()?
        .flatten();
    if record.hidden {
        crate::devserver::set_window_visibility(&conn, &record.window_id, false).await?;
        recheck()?;
        if let Some(gateway) = &conn.gateway {
            gateway.require_operation(epoch)?;
        }
        if let Err(error) = crate::refresh_devserver_windows(state, id, &conn).await {
            tracing::warn!(devserver = %id, %error, "refreshing devserver windows after unhide failed");
        }
        recheck()?;
    }
    let target = crate::devserver::window_navigation_url(&conn, record).await?;
    recheck()?;
    if let Some(gateway) = &conn.gateway {
        gateway.require_operation(epoch)?;
    }
    crate::devserver::install_gateway_webview_session(app, &conn, None)?;
    recheck()?;
    spawn_gateway_version_hint_probe(state, &conn, &record.prefix);
    let url = mobile_window_target_url(state, &target, record, crate::serve::desktop_holder_tag())?;
    Ok(PreparedRemoteNav {
        devserver_id: id.to_string(),
        conn,
        url,
        operation_epoch: epoch,
        opened,
    })
}

/// Commit a prepared remote-window navigation through
/// `wireguard::navigate_guarded`.
pub(crate) async fn commit_prepared_remote_nav<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    webview: tauri::WebviewWindow<R>,
    prepared: PreparedRemoteNav,
    claim: crate::state::NavigationClaim,
    reconnect: Option<(u64, u64)>,
    prepared_commit: Option<crate::close_preflight::PreparedMobileCommit>,
) -> Result<(), String> {
    crate::wireguard::navigate_guarded(
        app,
        state,
        &prepared.devserver_id,
        &prepared.conn,
        webview,
        prepared.url,
        crate::wireguard::NavigationFence {
            operation_epoch: prepared.operation_epoch,
            reconnect,
            opened: Some(prepared.opened),
            claim,
            prepared_commit,
            departure_tx: None,
        },
    )
    .await
}

/// Open a connected devserver in the single webview: mint the window record,
/// refresh the feed, resolve the tenant URL (a gateway devserver's through a
/// validated entry exchange, a direct one's from the record's token), reinstall
/// a gateway's session cookies (the install returns only after the cookie store
/// confirms both), stamp the boot query parameters, and navigate.
pub(crate) async fn mobile_open_devserver(
    state: &Arc<crate::AppState>,
    id: &str,
    kind: chan_server::WindowKind,
    path: Option<String>,
    start_terminal: bool,
) -> Result<(), String> {
    let app = mobile_app_handle()
        .ok_or_else(|| "the mobile app handle is not ready; connect again".to_string())?;
    mobile_open_devserver_with_app(&app, state, id, kind, path, start_terminal).await
}

pub(crate) async fn mobile_open_devserver_with_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    kind: chan_server::WindowKind,
    path: Option<String>,
    start_terminal: bool,
) -> Result<(), String> {
    let prepared = prepare_open_devserver(app, state, id, kind, path, start_terminal).await?;
    let webview = app
        .get_webview_window("main")
        .or_else(|| app.webview_windows().into_values().next())
        .ok_or_else(|| "no webview to open the devserver in".to_string())?;
    commit_prepared_remote_nav(
        app,
        state,
        webview,
        prepared,
        crate::state::NavigationClaim::Force,
        None,
        None,
    )
    .await
}

/// Navigate `"main"` to an already-existing remote window record on a connected
/// devserver, unhiding it if hidden and, for a gateway devserver, reinstalling
/// the WebView session cookies first.
pub(crate) async fn mobile_open_existing_window(
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
) -> Result<(), String> {
    let app = mobile_app_handle()
        .ok_or_else(|| "the mobile app handle is not ready; connect again".to_string())?;
    mobile_open_existing_window_with_app(&app, state, id, record).await
}

pub(crate) async fn mobile_open_existing_window_with_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
) -> Result<(), String> {
    mobile_open_existing_window_with_app_inner(app, state, id, record, None).await
}

#[cfg(test)]
pub(crate) async fn mobile_open_existing_window_with_app_guarded<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
    generation: u64,
    navigation_epoch: u64,
) -> Result<(), String> {
    mobile_open_existing_window_with_app_inner(
        app,
        state,
        id,
        record,
        Some((generation, navigation_epoch)),
    )
    .await
}

async fn mobile_open_existing_window_with_app_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
    guard: Option<(u64, u64)>,
) -> Result<(), String> {
    let prepared = prepare_open_existing_window(app, state, id, record, guard).await?;
    let webview = app
        .get_webview_window("main")
        .ok_or_else(|| "no main webview to open the devserver in".to_string())?;
    commit_prepared_remote_nav(
        app,
        state,
        webview,
        prepared,
        crate::state::NavigationClaim::Force,
        guard,
        None,
    )
    .await
}

/// The loopback launcher URL back-to-Computers navigates home to: the
/// embedded library's root carrying its per-launch bearer token, the same URL
/// the single webview boots on.
pub(crate) fn mobile_launcher_url(state: &crate::AppState) -> Result<url::Url, String> {
    let embedded = state
        .embedded()
        .ok_or_else(|| "the local library is not running".to_string())?;
    launcher_url_for_addr(embedded.addr(), &embedded.launcher_token())
}

/// The launcher root URL for an embedded loopback address and bearer token.
pub(crate) fn launcher_url_for_addr(
    addr: std::net::SocketAddr,
    token: &str,
) -> Result<url::Url, String> {
    url::Url::parse_with_params(&format!("http://{addr}/"), &[("t", token)])
        .map_err(|e| format!("launcher URL: {e}"))
}

/// Navigate `window` back to the loopback launcher URL, staging launcher
/// metadata in `PendingNavigationTicket` so committed remote state stays
/// intact if the navigation fails before commit.
pub(crate) fn navigate_main_to_launcher<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &crate::AppState,
) -> Result<(), String> {
    navigate_main_to_launcher_with_options(
        window.app_handle(),
        window,
        state,
        crate::state::NavigationClaim::Force,
        None,
        None,
        None,
        true,
    )
    .map(|_| ())
}

/// Navigate `"main"` to the loopback launcher under `claim` on the UI thread.
pub(crate) fn navigate_main_to_launcher_with_claim<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &crate::AppState,
    claim: crate::state::NavigationClaim,
) -> Result<(), String> {
    navigate_main_to_launcher_with_options(app, window, state, claim, None, None, None, false)
        .map(|_| ())
}

/// Navigate `"main"` to the loopback launcher on the UI thread for an async
/// SPA or native-Back leave, never parking on `computers_unavailable_url()`
/// when the listener is unproved and writing `pending_show_card` only when
/// staging succeeds.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn navigate_main_to_launcher_with_prepared_async<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &Arc<crate::AppState>,
    claim: crate::state::NavigationClaim,
    prepared_commit: Option<crate::close_preflight::PreparedMobileCommit>,
    pending_show_card: Option<Option<String>>,
    departure_tx: Option<tokio::sync::oneshot::Sender<bool>>,
) -> Result<u64, String> {
    let abort_restore = prepared_commit.as_ref().map(|p| {
        (
            p.operation_id.clone(),
            p.document_id.clone(),
            p.committed_gen,
            p.native_incarnation,
        )
    });
    let app_for_ui = app.clone();
    let window_for_ui = window.clone();
    let state_for_ui = Arc::clone(state);
    match crate::dispatch_on_main_thread_cancellable(app, None, move || {
        navigate_main_to_launcher_with_options(
            &app_for_ui,
            &window_for_ui,
            &state_for_ui,
            claim,
            prepared_commit,
            pending_show_card,
            departure_tx,
            false,
        )
    })
    .await
    {
        Ok(result) => result,
        Err(error) => {
            if let Some((op_id, doc_id, committed_gen, native_incarnation)) = abort_restore {
                crate::close_preflight::restore_operation_if_same_document_unowned(
                    state,
                    window,
                    native_incarnation,
                    committed_gen,
                    &op_id,
                    &doc_id,
                );
            }
            Err(format!("scheduling launcher navigation: {error}"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn navigate_main_to_launcher_with_options<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &crate::AppState,
    claim: crate::state::NavigationClaim,
    prepared_commit: Option<crate::close_preflight::PreparedMobileCommit>,
    pending_show_card: Option<Option<String>>,
    departure_tx: Option<tokio::sync::oneshot::Sender<bool>>,
    park_on_unproved: bool,
) -> Result<u64, String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = crate::timing::Span::new("launcher.navigate");
    if !state
        .listeners_proved
        .load(std::sync::atomic::Ordering::Acquire)
    {
        if let Some(prepared) = prepared_commit {
            crate::close_preflight::restore_operation_if_same_document_unowned(
                state,
                window,
                prepared.native_incarnation,
                prepared.committed_gen,
                &prepared.operation_id,
                &prepared.document_id,
            );
        }
        if park_on_unproved {
            crate::show_computers_unavailable_on_ui_thread(window, state);
        }
        schedule_listener_recovery(app);
        return Err("the local launcher listener is not proved".into());
    }
    let url = match mobile_launcher_url(state) {
        Ok(url) => url,
        Err(error) => {
            if let Some(prepared) = prepared_commit {
                crate::close_preflight::restore_operation_if_same_document_unowned(
                    state,
                    window,
                    prepared.native_incarnation,
                    prepared.committed_gen,
                    &prepared.operation_id,
                    &prepared.document_id,
                );
            }
            return Err(error);
        }
    };
    #[cfg(feature = "diagnostic-log")]
    crate::timing::mark("launcher.dispatch.before");
    let meta = crate::state::StagedNavigationMeta {
        target_selected_wireguard: None,
        target_last_remote_origin: None,
        target_computers_error_page: false,
        target_transport_seed: None,
        pending_show_card,
        prepared_commit,
        departure_tx,
    };
    let dispatch_id = crate::navigate_main_on_ui_thread(app, window, state, url, claim, meta)
        .map_err(|e| format!("returning to Computers: {e}"))?;
    #[cfg(feature = "diagnostic-log")]
    crate::timing::mark("launcher.dispatch.sent");
    state.devserver_feed.ping_now();
    Ok(dispatch_id)
}

/// Ensure the loopback launcher listener is proved before a user-initiated
/// leave without parking the outgoing page on `computers_unavailable_url()`.
pub(crate) async fn ensure_computers_listener_for_leave<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
) -> Result<(), String> {
    let _ = mobile_launcher_url(state)?;
    if state
        .mobile_suspended
        .load(std::sync::atomic::Ordering::Acquire)
    {
        schedule_listener_recovery(app);
        return Err("the local launcher listener is not proved while suspended".into());
    }
    if let Err(error) = restart_listeners_for_epoch_inner(app, state, None, false).await {
        schedule_listener_recovery(app);
        return Err(error);
    }
    if !state
        .listeners_proved
        .load(std::sync::atomic::Ordering::Acquire)
    {
        schedule_listener_recovery(app);
        return Err("the local launcher listener is not proved".into());
    }
    state.cancel_listener_recovery();
    state.clear_non_parking_reload();
    Ok(())
}

/// Commit a native platform Back / swipe gesture onto `"main"`'s UI thread
/// after preflight, listener proof, and commit prepare completed.
pub(crate) async fn mobile_back_to_computers_for_native_back<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    claim: crate::state::NavigationClaim,
    prepared: Option<crate::close_preflight::PreparedMobileCommit>,
) -> Result<crate::close_preflight::MobileLeaveOutcome, String> {
    let Some(window) = app.get_webview_window("main") else {
        return Err("main WebView is unavailable".into());
    };
    match navigate_main_to_launcher_with_prepared_async(
        app, &window, state, claim, prepared, None, None,
    )
    .await
    {
        Ok(_) => Ok(crate::close_preflight::MobileLeaveOutcome::Navigated),
        Err(err) if err.contains("listener is not proved") => Ok(
            crate::close_preflight::MobileLeaveOutcome::stayed("launcher_unavailable"),
        ),
        Err(err) if err.contains("superseded") || err.contains("commit gate refused") => {
            Ok(crate::close_preflight::MobileLeaveOutcome::stayed(err))
        }
        Err(err) => Err(err),
    }
}

/// Core implementation of `mobile_back_to_computers`, supporting both
/// user-initiated `mobile_back_to_computers` (`reason` is
/// `None | Some("user")`) and externally forced `window_discarded` /
/// `window_hidden` returns with pre-claim stale-window and coalescing guards.
pub(crate) async fn mobile_back_to_computers_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &Arc<crate::AppState>,
    reason: Option<String>,
    window_id: Option<String>,
) -> Result<crate::close_preflight::MobileLeaveOutcome, String> {
    match reason.as_deref() {
        Some("window_discarded" | "window_hidden") => {
            // Evaluate all three stale/coalescing guards BEFORE bumping
            // navigation_epoch or retiring any active preflight waiter.
            let (committed_url, ticket) = state.capture_committed_url_and_ticket();
            if committed_url
                .as_ref()
                .is_some_and(|url| crate::is_loopback_launcher_page(state, url))
            {
                return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(
                    "already_on_launcher",
                ));
            }
            let url_for_wid = committed_url.or_else(|| window.url().ok());
            let current_wid = url_for_wid.as_ref().and_then(|url| {
                url.query_pairs()
                    .find(|(k, _)| k == "w")
                    .map(|(_, v)| v.into_owned())
                    .filter(|w| !w.is_empty())
            });
            if let Some(wid) = window_id.as_deref().filter(|w| !w.is_empty()) {
                if current_wid.as_deref() != Some(wid) {
                    return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(
                        "stale_window_echo",
                    ));
                }
            }
            if crate::close_preflight::is_forced_return_coalesced(
                state,
                ticket.page_generation,
                current_wid.as_deref(),
            ) {
                return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(
                    "coalesced",
                ));
            }
            // Externally forced return runs no interactive prompt: retire only
            // unfrozen report waiters before proving the launcher so an
            // in-flight finalize waiter stays intact if launcher proof fails;
            // staging the navigation adopts active finalizes for recovery.
            {
                let nav = state
                    .navigation_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if nav.committed.committed_gen == ticket.page_generation
                    && nav.navigation_epoch == ticket.navigation_epoch
                {
                    state.close_preflight.retire_reports_only();
                }
            }
            if ensure_computers_listener_for_leave(app, state)
                .await
                .is_err()
            {
                return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(
                    "launcher_unavailable",
                ));
            }
            match navigate_main_to_launcher_with_prepared_async(
                app,
                window,
                state,
                crate::state::NavigationClaim::Exact(ticket),
                None,
                None,
                None,
            )
            .await
            {
                Ok(_) => Ok(crate::close_preflight::MobileLeaveOutcome::Navigated),
                Err(err) if err.contains("superseded") => Ok(
                    crate::close_preflight::MobileLeaveOutcome::stayed("coalesced"),
                ),
                Err(err) => Err(err),
            }
        }
        None | Some("user") => {
            let (_current, entry_ticket) = state.capture_committed_url_and_ticket();
            let approved = match crate::close_preflight::run_mobile_leave_preflight(
                state,
                window,
                entry_ticket.page_generation,
                crate::close_preflight::ClosePreflightAction::SwitchComputers,
                crate::close_preflight::NORMAL_DRAIN_MS,
                crate::close_preflight::ActiveTransferKind::None,
                true,
            )
            .await
            {
                crate::close_preflight::MobilePreflightDecision::Cancel { reason } => {
                    return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(reason));
                }
                crate::close_preflight::MobilePreflightDecision::Bypass { .. }
                | crate::close_preflight::MobilePreflightDecision::ProceedUnverified => None,
                crate::close_preflight::MobilePreflightDecision::Proceed(approved) => {
                    Some(approved)
                }
            };
            let ticket = match state.claim_async_leave_ticket_for(entry_ticket) {
                Ok(ticket) => ticket,
                Err(_) => {
                    return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(
                        "navigation_changed",
                    ));
                }
            };
            if ensure_computers_listener_for_leave(app, state)
                .await
                .is_err()
            {
                return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(
                    "launcher_unavailable",
                ));
            }
            if !state.navigation_ticket_matches(ticket) {
                return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(
                    "navigation_changed",
                ));
            }
            let prepared = if let Some(approved) = approved {
                match crate::close_preflight::run_mobile_commit_prepare(
                    state,
                    window,
                    approved,
                    crate::close_preflight::ActiveTransferKind::None,
                )
                .await
                {
                    crate::close_preflight::MobileCommitPrepareOutcome::Ready(prepared) => {
                        Some(prepared)
                    }
                    crate::close_preflight::MobileCommitPrepareOutcome::Aborted { reason } => {
                        return Ok(crate::close_preflight::MobileLeaveOutcome::stayed(reason));
                    }
                }
            } else {
                None
            };
            match navigate_main_to_launcher_with_prepared_async(
                app,
                window,
                state,
                crate::state::NavigationClaim::Exact(ticket),
                prepared,
                None,
                None,
            )
            .await
            {
                Ok(_) => Ok(crate::close_preflight::MobileLeaveOutcome::Navigated),
                Err(err) if err.contains("superseded") || err.contains("commit gate refused") => {
                    Ok(crate::close_preflight::MobileLeaveOutcome::stayed(err))
                }
                Err(err) => Err(err),
            }
        }
        Some(other) => Err(format!("unknown mobile_back_to_computers reason {other:?}")),
    }
}

/// Back to Computers: re-navigate the invoking webview to the loopback
/// launcher URL. Registered on the mobile build only; the native affordance
/// that invokes it lives in the app scaffold.
#[tauri::command]
pub(crate) async fn mobile_back_to_computers<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<crate::AppState>>,
    reason: Option<String>,
    window_id: Option<String>,
) -> Result<crate::close_preflight::MobileLeaveOutcome, String> {
    mobile_back_to_computers_impl(
        window.app_handle(),
        &window,
        state.inner(),
        reason,
        window_id,
    )
    .await
}

#[cfg(test)]
pub(crate) fn start_wireguard_recovery<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
) -> Result<Vec<RecoveryAnswer>, String> {
    let suspend_epoch = state
        .suspend_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    start_wireguard_recovery_scoped_sync(
        app,
        state,
        ticket,
        suspend_epoch,
        &RecoveryScope::All,
        false,
        None,
    )
    .map(|jobs| jobs.into_iter().map(|job| job.first).collect())
    .map_err(StartRecoveryError::into_message)
}

fn spawn_recovery_job<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    jobs: &mut std::collections::HashMap<String, RecoveryJob>,
    id: String,
    epoch: u64,
    suspend_epoch: u64,
    target_origin: Option<String>,
) -> StartedRecoveryJob {
    let job_id = state
        .next_recovery_job_id
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let cancel = CancellationToken::new();
    let (first_tx, first_rx) = watch::channel(None);
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    jobs.insert(
        id.clone(),
        RecoveryJob {
            job_id,
            generation: epoch,
            suspend_epoch,
            target_origin: target_origin.clone(),
            cancel: cancel.clone(),
            first: first_rx.clone(),
            finished: Arc::clone(&finished),
        },
    );
    let started = StartedRecoveryJob {
        gateway_id: id.clone(),
        job_id,
        epoch,
        suspend_epoch,
        cancel: cancel.clone(),
        first: first_rx,
    };
    let app = app.clone();
    let state = Arc::clone(state);
    let gw_id = id.clone();
    let worker = RecoveryWorker {
        id,
        job_id,
        epoch,
        suspend_epoch,
        target_origin,
        cancel,
        first: first_tx,
    };
    tauri::async_runtime::spawn(async move {
        let recovered = recover_gateway(&app, &state, worker).await;
        finished.store(true, std::sync::atomic::Ordering::SeqCst);
        if recovered {
            crate::reload_terminated_main_for_gateway(&app, &state, &gw_id).await;
        }
    });
    started
}

/// Start one retry worker per selected saved gateway. A later suspend
/// supersedes the ticket; a failed refresh keeps retrying without dropping
/// protected traffic outside the tunnel.
async fn start_wireguard_recovery_scoped<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
    active_suspend_epoch: u64,
    scope: &RecoveryScope,
    from_command: bool,
    command_superseded: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Vec<StartedRecoveryJob>, StartRecoveryError> {
    #[cfg(test)]
    {
        let barrier_key = match scope {
            RecoveryScope::Gateway { origin, .. } => Some(Some(origin.clone())),
            RecoveryScope::All => Some(None),
            RecoveryScope::ListenersOnly(_) => None,
        };
        if let Some(key) = barrier_key {
            let barrier = state.pre_registration_barriers.lock().unwrap().remove(&key);
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
        }
    }
    start_wireguard_recovery_scoped_sync(
        app,
        state,
        ticket,
        active_suspend_epoch,
        scope,
        from_command,
        command_superseded,
    )
}

fn start_wireguard_recovery_scoped_sync<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
    active_suspend_epoch: u64,
    scope: &RecoveryScope,
    from_command: bool,
    command_superseded: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Vec<StartedRecoveryJob>, StartRecoveryError> {
    #[cfg(test)]
    if let Some(error) = state.resume_error.lock().unwrap().clone() {
        return Err(StartRecoveryError::Failed(error));
    }
    if state
        .mobile_suspended
        .load(std::sync::atomic::Ordering::Acquire)
        || state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != active_suspend_epoch
    {
        return Err(StartRecoveryError::Superseded(
            "mobile recovery was superseded by another background transition".into(),
        ));
    }
    if command_superseded.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
        return Err(StartRecoveryError::Superseded(
            "mobile recovery was superseded by page navigation".into(),
        ));
    }
    if let RecoveryScope::Gateway { id, origin } = scope {
        let current = verified_current_gateway_origin(app, state);
        if current
            .as_ref()
            .is_none_or(|(gw, cur_origin)| gw != id || cur_origin != origin)
        {
            return Err(StartRecoveryError::Superseded(
                "mobile recovery was superseded by page navigation".into(),
            ));
        }
    }
    let Some(fabric) = state.gateway_manager.fabric.get() else {
        if from_command {
            if let RecoveryScope::Gateway { id, .. } = scope {
                let mut jobs = state.recovery_jobs.lock().unwrap();
                if state
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire)
                    || state
                        .suspend_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                        != active_suspend_epoch
                {
                    return Err(StartRecoveryError::Superseded(
                        "mobile recovery was superseded by another background transition".into(),
                    ));
                }
                if command_superseded.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire))
                {
                    return Err(StartRecoveryError::Superseded(
                        "mobile recovery was superseded by page navigation".into(),
                    ));
                }
                if let Some(old) = jobs.remove(id) {
                    let _events = state.recovery_event_lock.lock().unwrap();
                    old.cancel.cancel();
                }
            }
        }
        return Ok(Vec::new());
    };
    let Some(ticket) = ticket else {
        return Ok(Vec::new());
    };
    let epoch = ticket & !1;
    if fabric.resume_ticket() != epoch
        || state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
        || state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != active_suspend_epoch
    {
        return Err(StartRecoveryError::Superseded(
            "WireGuard: foreground attempt superseded".into(),
        ));
    }
    let ids = state
        .store
        .lock()
        .unwrap()
        .get()
        .map_err(|error| StartRecoveryError::Failed(error.to_string()))?
        .gateways
        .into_iter()
        .filter(|gateway| {
            gateway.enabled
                && match scope {
                    RecoveryScope::All => true,
                    RecoveryScope::Gateway { id, .. } => gateway.id == *id,
                    RecoveryScope::ListenersOnly(_) => false,
                }
        })
        .map(|gateway| gateway.id)
        .collect::<Vec<_>>();
    let current_page = matches!(scope, RecoveryScope::All)
        .then(|| verified_current_gateway_origin(app, state))
        .flatten();
    let mut started = Vec::with_capacity(ids.len());
    for id in ids {
        let job = {
            let mut jobs = state.recovery_jobs.lock().unwrap();
            if fabric.resume_ticket() != epoch
                || state
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire)
                || state
                    .suspend_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    != active_suspend_epoch
            {
                return Err(StartRecoveryError::Superseded(
                    "WireGuard: foreground attempt superseded".into(),
                ));
            }
            if command_superseded.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
                return Err(StartRecoveryError::Superseded(
                    "mobile recovery was superseded by page navigation".into(),
                ));
            }
            let existing_active = jobs.get(&id).filter(|job| {
                job.generation == epoch
                    && job.suspend_epoch == active_suspend_epoch
                    && !job.finished.load(std::sync::atomic::Ordering::Acquire)
                    && !job.cancel.is_cancelled()
            });
            match scope {
                RecoveryScope::Gateway { origin, .. } => {
                    if let Some(old) = jobs.remove(&id) {
                        let _events = state.recovery_event_lock.lock().unwrap();
                        old.cancel.cancel();
                    }
                    spawn_recovery_job(
                        app,
                        state,
                        &mut jobs,
                        id,
                        epoch,
                        active_suspend_epoch,
                        Some(origin.clone()),
                    )
                }
                RecoveryScope::All => {
                    let requested_origin = current_page
                        .as_ref()
                        .filter(|(gw, _)| gw == &id)
                        .map(|(_, origin)| origin.clone());
                    let reuse = existing_active.filter(|existing| {
                        existing.target_origin.is_some() || requested_origin.is_none()
                    });
                    if let Some(existing) = reuse {
                        StartedRecoveryJob {
                            gateway_id: id,
                            job_id: existing.job_id,
                            epoch: existing.generation,
                            suspend_epoch: existing.suspend_epoch,
                            cancel: existing.cancel.clone(),
                            first: existing.first.clone(),
                        }
                    } else {
                        if let Some(old) = jobs.remove(&id) {
                            let _events = state.recovery_event_lock.lock().unwrap();
                            old.cancel.cancel();
                        }
                        spawn_recovery_job(
                            app,
                            state,
                            &mut jobs,
                            id,
                            epoch,
                            active_suspend_epoch,
                            requested_origin,
                        )
                    }
                }
                RecoveryScope::ListenersOnly(_) => unreachable!("filtered out above"),
            }
        };
        started.push(job);
    }
    Ok(started)
}

async fn recover_gateway<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    worker: RecoveryWorker,
) -> bool {
    let RecoveryWorker {
        id,
        job_id,
        epoch,
        suspend_epoch,
        target_origin,
        cancel,
        first,
    } = worker;
    let fabric = state
        .gateway_manager
        .fabric
        .get()
        .expect("recovery fabric exists");
    let owner = crate::wireguard::RefreshOwner::for_job(job_id);
    let _claim_guard = OwnerClaimGuard {
        fabric,
        id: &id,
        owner,
    };
    let is_stale = || {
        cancel.is_cancelled()
            || state
                .mobile_suspended
                .load(std::sync::atomic::Ordering::Acquire)
            || state
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != suspend_epoch
            || fabric.resume_ticket() != epoch
    };
    let mut delay = RECOVERY_INITIAL_BACKOFF;
    #[cfg(test)]
    if let Some(first) = *fabric.first_recovery_backoff.lock().unwrap() {
        delay = first;
    }
    let mut first_pending = true;
    loop {
        if is_stale() {
            break;
        }
        let mut refresh_timed_out = false;
        let enabled = state.store.lock().unwrap().get().is_ok_and(|cfg| {
            cfg.gateways
                .iter()
                .any(|gateway| gateway.id == id && gateway.enabled)
        });
        if !enabled {
            break;
        }
        let result = async {
            tokio::select! {
                _ = cancel.cancelled() => return Err("WireGuard: foreground attempt superseded".into()),
                settled = fabric.settled_gateway(&id) => settled?,
            }
            if is_stale() {
                return Err("WireGuard: foreground attempt superseded".into());
            }
            crate::wireguard::reconcile_saved(state, &id)?;
            tokio::select! {
                _ = cancel.cancelled() => return Err("WireGuard: foreground attempt superseded".into()),
                settled = fabric.settled_gateway(&id) => settled?,
            }
            // Do not precheck the aggregate `fabric.view` refusal here: a
            // single refused sibling ingress must not block a healthy page or
            // public destination, and `refresh_gateway_for_origin` enforces
            // the target ingress and whole-gateway refusals directly.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("WireGuard: foreground attempt superseded".into()),
                result = fabric.refresh_gateway_for_origin(
                    &id,
                    target_origin.as_deref(),
                    REFRESH_WAIT,
                    owner,
                ) => {
                    refresh_timed_out = result == Err(crate::wireguard::RefreshError::TimedOut);
                    result?
                }
            }
            if is_stale() {
                return Err("WireGuard: foreground attempt superseded".into());
            }
            Ok(())
        }
        .await;
        if is_stale() {
            break;
        }
        if first_pending {
            let _ = first.send(Some(result.clone()));
            first_pending = false;
        }
        match result {
            Ok(()) => {
                if !is_stale() {
                    let (status, _, _) = fabric.view(&id);
                    tracing::info!(
                        gateway = %id,
                        status = status.as_deref().unwrap_or("unconfigured"),
                        "gateway transport after foreground attempt"
                    );
                    crate::gateway::resync_roster_polls(app, state);
                    crate::resync_rostered_devserver_polls(state);
                    state.devserver_feed.ping_now();
                    crate::refresh_launcher(app, state);
                    #[cfg(test)]
                    let pre_pub = state
                        .pre_publication_barriers
                        .lock()
                        .unwrap()
                        .remove(&job_id);
                    #[cfg(test)]
                    if let Some(barrier) = pre_pub {
                        barrier.hit().await;
                    }
                    emit_recovery_state(
                        app,
                        state,
                        RecoveryPhase::Ready,
                        RecoveryImpact::Gateway {
                            id: &id,
                            origin: target_origin.as_deref(),
                        },
                        None,
                        false,
                        Some(RecoveryEventFence::Gateway(GatewayEventFence {
                            epoch,
                            suspend_epoch,
                            cancel: &cancel,
                        })),
                    )
                    .await;
                    tracing::info!(gateway = %id, "gateway foreground recovery ready");
                    return true;
                }
                tracing::info!(gateway = %id, "gateway foreground recovery ready");
                return false;
            }
            Err(error) => {
                tracing::warn!(gateway = %id, %error, "gateway foreground recovery retry scheduled");
                if !is_stale() {
                    #[cfg(test)]
                    let pre_pub = state
                        .pre_publication_barriers
                        .lock()
                        .unwrap()
                        .remove(&job_id);
                    #[cfg(test)]
                    if let Some(barrier) = pre_pub {
                        barrier.hit().await;
                    }
                    emit_recovery_state(
                        app,
                        state,
                        RecoveryPhase::Retrying,
                        RecoveryImpact::Gateway {
                            id: &id,
                            origin: target_origin.as_deref(),
                        },
                        Some(&error),
                        false,
                        Some(RecoveryEventFence::Gateway(GatewayEventFence {
                            epoch,
                            suspend_epoch,
                            cancel: &cancel,
                        })),
                    )
                    .await;
                    crate::fallback_terminated_main_to_computers(app, state, &id).await;
                }
            }
        }
        // After a wait that timed out, a refresh that answers before or
        // during the backoff ends it: the next attempt joins the answer
        // instead of waiting out the delay. Any other failure keeps the
        // whole backoff.
        let answered = async {
            if refresh_timed_out {
                fabric
                    .refresh_answered_for_origin(&id, target_origin.as_deref(), owner)
                    .await;
            } else {
                futures::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(delay) => {}
            () = answered => {}
        }
        delay = (delay * 2).min(RECOVERY_MAX_BACKOFF);
    }
    false
}

/// The foreground generation captured after a platform start notification.
#[derive(Clone, Copy, Debug)]
pub struct ResumeTicket {
    fabric: Option<u64>,
    pub(crate) suspend_epoch: u64,
    captured_reload_id: u64,
}

/// Whether the current foreground recovery barrier completed. Gateway
/// attempts continue independently after the listeners and global resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeOutcome {
    Complete,
    Superseded,
    RecoveryFailed(String),
}

/// Pause protected transport and polls when the platform backgrounds the app.
pub fn suspend_mobile<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<(), String> {
    let state = app
        .try_state::<Arc<crate::AppState>>()
        .ok_or("mobile state is unavailable")?;
    {
        let mut epoch = state.listener_proof_epoch.lock().unwrap();
        let _events = state.recovery_event_lock.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        state
            .suspend_epoch
            .fetch_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |epoch| Some(epoch.wrapping_add(2) | 1),
            )
            .expect("infallible suspend_epoch update");
        state
            .mobile_suspended
            .store(true, std::sync::atomic::Ordering::Release);
        state
            .listeners_proved
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(fabric) = state.gateway_manager.fabric.get() {
            fabric.set_proxy_loopback_allowed(false);
        }
        state.clear_non_parking_reload();
    }
    {
        let mut slots = state.recovery_now.lock().unwrap();
        for (_, active) in slots.drain() {
            active
                .superseded
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
    state.cancel_recovery_jobs();
    state.clear_non_parking_reload();
    // Tunnels live in the foreground only; `mobile_suspended` is already set,
    // so a tunnel still opening is refused rather than kept.
    state.tunnels.close_all();
    if let Some(fabric) = state.gateway_manager.fabric.get() {
        fabric.suspend();
    }
    crate::gateway::pause_polls_for_suspend(&state);
    Ok(())
}

/// Capture the current foreground generation for an ordered resume barrier.
pub fn foreground_resume_ticket<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<ResumeTicket, String> {
    let state = app
        .try_state::<Arc<crate::AppState>>()
        .ok_or("mobile state is unavailable")?;
    let captured_reload_id = state.current_non_parking_reload_id();
    let suspend_epoch = state
        .suspend_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let fabric = state
        .gateway_manager
        .fabric
        .get()
        .map(|fabric| fabric.resume_ticket());
    Ok(ResumeTicket {
        fabric,
        suspend_epoch,
        captured_reload_id,
    })
}

/// Release the global suspension and foreground polls after listener proof.
/// Gateway workers continue independently and report their own events.
pub async fn complete_mobile_foreground_resume<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    ticket: ResumeTicket,
) -> Result<ResumeOutcome, String> {
    let state = app
        .try_state::<Arc<crate::AppState>>()
        .ok_or("mobile state is unavailable")?;
    let current = {
        let _events = state.recovery_event_lock.lock().unwrap();
        let matches_epoch = state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            == ticket.suspend_epoch;
        let matches_fabric = state
            .gateway_manager
            .fabric
            .get()
            .zip(ticket.fabric)
            .is_none_or(|(fabric, expected)| fabric.resume_ticket() == expected);
        if matches_epoch && matches_fabric {
            state.clear_non_parking_reload_for_operation(
                ticket.suspend_epoch,
                ticket.fabric,
                Some(ticket.captured_reload_id),
                None,
            );
            true
        } else {
            false
        }
    };
    if !current {
        return Ok(ResumeOutcome::Superseded);
    }
    Ok(complete_foreground_resume_with_epoch(
        app,
        &state,
        ticket.fabric,
        Some(ticket.suspend_epoch),
    )
    .await)
}

fn scope_remote_origin_changed(
    state: &crate::AppState,
    scope: &RecoveryScope,
    sampled_remote: &Option<(String, String)>,
) -> bool {
    let current = state.last_remote_origin_snapshot();
    match scope {
        RecoveryScope::Gateway { .. } | RecoveryScope::ListenersOnly(_) => {
            current.as_ref() != sampled_remote.as_ref()
        }
        RecoveryScope::All => current.is_some() && current.as_ref() != sampled_remote.as_ref(),
    }
}

/// Retry the current page's listener and gateway path. Calls for the same
/// page scope join one run; other scopes proceed after listener proof.
#[tauri::command]
pub(crate) async fn mobile_recover_connection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<crate::AppState>>,
) -> Result<RecoveryCommandResult, String> {
    mobile_recover_connection_internal(&app, &window, state.inner(), true).await
}

/// Internal entry point shared by the `mobile_recover_connection` Tauri
/// command and `reload_window` after close preflight passes.
pub(crate) async fn mobile_recover_connection_internal<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &Arc<crate::AppState>,
    park_on_failure: bool,
) -> Result<RecoveryCommandResult, String> {
    let state = Arc::clone(state);
    let entry_suspend_epoch = state
        .suspend_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let entry_ticket = state
        .gateway_manager
        .fabric
        .get()
        .map(|fabric| fabric.resume_ticket());
    let entry_nav_ticket = state.capture_navigation_ticket();
    let nav_epoch = entry_nav_ticket.navigation_epoch;
    let page_gen = entry_nav_ticket.page_generation;
    if entry_suspend_epoch & 1 != 0
        || state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
        || entry_ticket.is_some_and(|ticket| ticket & 1 != 0)
    {
        return Err("mobile recovery is unavailable while the app is suspended".into());
    }
    let (scope, sampled_remote) = recovery_scope_for_window(window, &state)?;
    #[cfg(test)]
    {
        let barrier = state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .remove("after-scope");
        if let Some(barrier) = barrier {
            barrier.hit().await;
        }
    }
    let mut answer = {
        let mut slots = state.recovery_now.lock().unwrap();
        if state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("mobile recovery is unavailable while the app is suspended".into());
        }
        if state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != entry_suspend_epoch
            || state
                .gateway_manager
                .fabric
                .get()
                .map(|fabric| fabric.resume_ticket())
                != entry_ticket
        {
            return Err("mobile recovery was superseded by another background transition".into());
        }
        let current_nav_ticket = state.capture_navigation_ticket();
        if current_nav_ticket.navigation_epoch != nav_epoch
            || current_nav_ticket.page_generation != page_gen
            || scope_remote_origin_changed(&state, &scope, &sampled_remote)
        {
            return Err("mobile recovery was superseded by page navigation".into());
        }
        if !park_on_failure {
            // Arm non-parking mode before inspecting active slots so joining an
            // already in-flight recovery or background retry keeps the mounted
            // editor unfrozen and unparked.
            if !state.arm_non_parking_reload(entry_nav_ticket, entry_suspend_epoch, entry_ticket) {
                if state
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return Err("mobile recovery is unavailable while the app is suspended".into());
                }
                if state
                    .suspend_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    != entry_suspend_epoch
                    || state
                        .gateway_manager
                        .fabric
                        .get()
                        .map(|fabric| fabric.resume_ticket())
                        != entry_ticket
                {
                    return Err(
                        "mobile recovery was superseded by another background transition".into(),
                    );
                }
                return Err("mobile recovery was superseded by page navigation".into());
            }
        }
        slots.retain(|_, active| {
            if active.superseded.load(std::sync::atomic::Ordering::Acquire) {
                return false;
            }
            let settled = active.answer.borrow();
            if matches!(&*settled, Some(RecoveryInvocationAnswer::Superseded(_))) {
                return false;
            }
            (settled.is_none() && active.answer.has_changed().is_ok())
                || active
                    .finished
                    .get()
                    .is_some_and(|at| at.elapsed() < RECOVERY_COMMAND_COOLDOWN)
        });
        if let Some(active) = slots.get(&scope) {
            if let Some(result) = active.answer.borrow().as_ref() {
                return match result {
                    RecoveryInvocationAnswer::Result(Ok(_)) => {
                        Ok(RecoveryCommandResult::too_soon())
                    }
                    RecoveryInvocationAnswer::Result(Err(error)) => Err(error.clone()),
                    RecoveryInvocationAnswer::Superseded(msg) => Err(msg.clone()),
                };
            }
            active.answer.clone()
        } else {
            if park_on_failure {
                state.clear_non_parking_reload_for_operation(
                    entry_suspend_epoch,
                    entry_ticket,
                    None,
                    Some(entry_nav_ticket),
                );
            }
            if let RecoveryScope::Gateway {
                id: gw_id,
                origin: new_origin,
            } = &scope
            {
                for (other_scope, other_active) in slots.iter() {
                    if let RecoveryScope::Gateway {
                        id: other_id,
                        origin: other_origin,
                    } = other_scope
                    {
                        if other_id == gw_id
                            && other_origin != new_origin
                            && other_active.answer.borrow().is_none()
                        {
                            other_active
                                .superseded
                                .store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                }
            }
            let invocation_id = state
                .next_recovery_invocation_id
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let superseded = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (send, receive) = watch::channel(None);
            let finished = Arc::new(OnceLock::new());
            slots.insert(
                scope.clone(),
                RecoveryInvocation {
                    invocation_id,
                    superseded: Arc::clone(&superseded),
                    finished: Arc::clone(&finished),
                    answer: receive.clone(),
                },
            );
            let app = app.clone();
            let state = Arc::clone(&state);
            let task_scope = scope.clone();
            let superseded_for_task = Arc::clone(&superseded);
            tauri::async_runtime::spawn(async move {
                #[cfg(test)]
                {
                    let gate = state.recovery_gate.lock().unwrap().clone();
                    state
                        .recovery_runs
                        .fetch_add(1, std::sync::atomic::Ordering::Release);
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                }
                let finish_superseded = |msg: String| {
                    let mut slots = state.recovery_now.lock().unwrap();
                    if slots
                        .get(&task_scope)
                        .is_some_and(|slot| slot.invocation_id == invocation_id)
                    {
                        slots.remove(&task_scope);
                    }
                    drop(slots);
                    let _ = send.send(Some(RecoveryInvocationAnswer::Superseded(msg)));
                };
                if state
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire)
                    || state
                        .suspend_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                        != entry_suspend_epoch
                    || state
                        .gateway_manager
                        .fabric
                        .get()
                        .map(|fabric| fabric.resume_ticket())
                        != entry_ticket
                {
                    finish_superseded(
                        "mobile recovery was superseded by another background transition".into(),
                    );
                    return;
                }
                if superseded_for_task.load(std::sync::atomic::Ordering::Acquire) {
                    finish_superseded("mobile recovery was superseded by page navigation".into());
                    return;
                }
                let outcome = tokio::time::timeout(Duration::from_secs(30), async {
                    let started_jobs = match complete_foreground_resume_inner(
                        &app,
                        &state,
                        entry_ticket,
                        Some(entry_suspend_epoch),
                        &task_scope,
                        true,
                        Some(&superseded_for_task),
                        park_on_failure,
                    )
                    .await
                    {
                        ForegroundResumeInner::Complete(jobs) => jobs,
                        ForegroundResumeInner::Superseded(msg) => {
                            return RecoveryInvocationAnswer::Superseded(msg);
                        }
                        ForegroundResumeInner::RecoveryFailed(error) => {
                            return RecoveryInvocationAnswer::Result(Err(error));
                        }
                    };
                    if let RecoveryScope::Gateway { id, origin } = &task_scope {
                        #[cfg(test)]
                        let pre_wait = state.pre_wait_barriers.lock().unwrap().remove(origin);
                        #[cfg(test)]
                        if let Some(barrier) = pre_wait {
                            barrier.hit().await;
                        }
                        return wait_started_job_first_attempt(
                            &app,
                            &state,
                            id,
                            origin,
                            entry_suspend_epoch,
                            started_jobs,
                            &superseded_for_task,
                        )
                        .await;
                    }
                    RecoveryInvocationAnswer::Result(Ok(RecoveryCommandResult::recovered()))
                })
                .await
                .unwrap_or_else(|_| {
                    RecoveryInvocationAnswer::Result(Err(
                        "mobile recovery timed out after 30 seconds".into(),
                    ))
                });
                if matches!(&outcome, RecoveryInvocationAnswer::Result(Err(_)))
                    && !state
                        .listeners_proved
                        .load(std::sync::atomic::Ordering::Acquire)
                    && !state
                        .mobile_suspended
                        .load(std::sync::atomic::Ordering::Acquire)
                    && state
                        .suspend_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                        == entry_suspend_epoch
                {
                    retry_listeners(
                        &app,
                        &state,
                        entry_ticket,
                        entry_suspend_epoch,
                        true,
                        Some(&superseded_for_task),
                        false,
                    );
                }
                match outcome {
                    RecoveryInvocationAnswer::Result(res) => {
                        let _ = finished.set(std::time::Instant::now());
                        let _ = send.send(Some(RecoveryInvocationAnswer::Result(res)));
                    }
                    RecoveryInvocationAnswer::Superseded(msg) => {
                        finish_superseded(msg);
                    }
                }
            });
            receive
        }
    };
    while answer.borrow().is_none() {
        answer
            .changed()
            .await
            .map_err(|_| "mobile recovery stopped without an answer".to_string())?;
    }
    let resolved = answer.borrow().clone().expect("recovery answer is set");
    match resolved {
        RecoveryInvocationAnswer::Result(result) => result,
        RecoveryInvocationAnswer::Superseded(msg) => Err(msg),
    }
}

async fn wait_started_job_first_attempt<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    id: &str,
    req_origin: &str,
    expected_suspend_epoch: u64,
    started_jobs: Vec<StartedRecoveryJob>,
    my_superseded: &std::sync::atomic::AtomicBool,
) -> RecoveryInvocationAnswer {
    let Some(fabric) = state.gateway_manager.fabric.get() else {
        if state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
            || state
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != expected_suspend_epoch
        {
            return RecoveryInvocationAnswer::Superseded(
                "mobile recovery was superseded by another background transition".into(),
            );
        }
        if my_superseded.load(std::sync::atomic::Ordering::Acquire) {
            return RecoveryInvocationAnswer::Superseded(
                "mobile recovery was superseded by page navigation".into(),
            );
        }
        let current = verified_current_gateway_origin(app, state);
        if current
            .as_ref()
            .is_none_or(|(cur_id, cur_origin)| cur_id != id || cur_origin != req_origin)
        {
            return RecoveryInvocationAnswer::Superseded(
                "mobile recovery was superseded by page navigation".into(),
            );
        }
        return RecoveryInvocationAnswer::Result(Ok(RecoveryCommandResult::recovered()));
    };
    let Some(mut job) = started_jobs.into_iter().find(|job| job.gateway_id == id) else {
        return RecoveryInvocationAnswer::Result(Err(
            "this gateway has no foreground recovery attempt".into(),
        ));
    };
    let check_epoch_and_page = || -> Option<String> {
        let current_suspend_epoch = state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        if state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
            || current_suspend_epoch != expected_suspend_epoch
            || current_suspend_epoch != job.suspend_epoch
            || fabric.resume_ticket() != job.epoch
        {
            return Some("mobile recovery was superseded by another background transition".into());
        }
        if my_superseded.load(std::sync::atomic::Ordering::Acquire) {
            return Some("mobile recovery was superseded by page navigation".into());
        }
        let current = verified_current_gateway_origin(app, state);
        if current
            .as_ref()
            .is_none_or(|(gw, origin)| gw != id || origin != req_origin)
        {
            return Some("mobile recovery was superseded by page navigation".into());
        }
        None
    };
    let finish_answer = |answer: Result<(), String>| {
        if let Some(reason) = check_epoch_and_page() {
            return RecoveryInvocationAnswer::Superseded(reason);
        }
        match answer {
            Ok(()) => RecoveryInvocationAnswer::Result(Ok(RecoveryCommandResult::recovered())),
            Err(error) => RecoveryInvocationAnswer::Result(Err(error)),
        }
    };
    loop {
        // Check `job.first` before `job.cancel`: once this worker already
        // published its first attempt result, a concurrent `All` sweep that
        // later replaced the finished worker must not discard the answer while
        // the foreground epoch and current page still match.
        if let Some(answer) = job.first.borrow().clone() {
            return finish_answer(answer);
        }
        #[cfg(test)]
        {
            let barrier = state
                .pre_wait_barriers
                .lock()
                .unwrap()
                .remove("after-empty-read");
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
        }
        if let Some(reason) = check_epoch_and_page() {
            return RecoveryInvocationAnswer::Superseded(reason);
        }
        let replaced = job.cancel.is_cancelled() || {
            let jobs = state.recovery_jobs.lock().unwrap();
            jobs.get(id).is_none_or(|cur| cur.job_id != job.job_id)
        };
        if replaced {
            if let Some(answer) = job.first.borrow().clone() {
                return finish_answer(answer);
            }
            return RecoveryInvocationAnswer::Superseded("mobile recovery was superseded".into());
        }
        tokio::select! {
            biased;
            () = job.cancel.cancelled() => {
                if let Some(answer) = job.first.borrow().clone() {
                    return finish_answer(answer);
                }
                return RecoveryInvocationAnswer::Superseded(
                    "mobile recovery was superseded".into(),
                );
            }
            changed = job.first.changed() => {
                if changed.is_err() {
                    if let Some(answer) = job.first.borrow().clone() {
                        return finish_answer(answer);
                    }
                    if let Some(reason) = check_epoch_and_page() {
                        return RecoveryInvocationAnswer::Superseded(reason);
                    }
                    if job.cancel.is_cancelled() {
                        return RecoveryInvocationAnswer::Superseded(
                            "mobile recovery was superseded".into(),
                        );
                    }
                    return RecoveryInvocationAnswer::Result(Err(
                        "gateway recovery stopped without an answer".into(),
                    ));
                }
            }
        }
    }
}

fn recovery_scope_for_window<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &crate::AppState,
) -> Result<(RecoveryScope, Option<(String, String)>), String> {
    if window.label() != "main" {
        return Err("mobile recovery requires the main window".into());
    }
    // Tauri grants the invoking frame's origin, but exposes the current
    // WebView URL here; a queued old-frame call can only affect the page now
    // selected in this single WebView.
    let current = window
        .url()
        .map_err(|error| format!("reading window URL: {error}"))?;
    if crate::is_loopback_launcher_page(state, &current) {
        let sampled_remote = state.last_remote_origin_snapshot();
        return Ok((RecoveryScope::All, sampled_remote));
    }
    if !matches!(current.scheme(), "http" | "https") || !current.origin().is_tuple() {
        return Err("mobile recovery requires the currently selected remote origin".into());
    }
    let origin = current.origin().ascii_serialization();
    let (known_origin, id) = state
        .last_remote_origin_snapshot()
        .and_then(|(known, id)| (known == origin).then_some((known, id)))
        .ok_or("mobile recovery requires the currently selected remote origin")?;
    let scope = crate::gateway::parse_synthesized_id(&id)
        .map(|(gateway, _, _)| RecoveryScope::Gateway {
            id: gateway,
            origin: origin.clone(),
        })
        .unwrap_or(RecoveryScope::ListenersOnly(origin));
    Ok((scope, Some((known_origin, id))))
}

fn embedded_probe_failed(proof: &std::io::Result<bool>) -> bool {
    matches!(proof, Ok(false))
        || matches!(proof, Err(error) if error.kind() != std::io::ErrorKind::WouldBlock)
}

pub(crate) async fn restart_listeners<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
) -> Result<(), String> {
    restart_listeners_for_epoch(app, state, None).await
}

pub(crate) async fn restart_listeners_for_epoch<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    expected_suspend_epoch: Option<u64>,
) -> Result<(), String> {
    restart_listeners_for_epoch_inner(app, state, expected_suspend_epoch, true).await
}

async fn restart_listeners_for_epoch_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    expected_suspend_epoch: Option<u64>,
    park_on_failure: bool,
) -> Result<(), String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = crate::timing::Span::new("listeners.proof");
    let check_epochs = |expected_proof: Option<u64>| -> Result<_, String> {
        let epoch = state.listener_proof_epoch.lock().unwrap();
        let current_suspend_epoch = state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        if expected_proof.is_some_and(|expected| *epoch != expected)
            || expected_suspend_epoch.is_some_and(|expected| current_suspend_epoch != expected)
        {
            return Err("mobile listener proof was superseded by a background transition".into());
        }
        Ok((epoch, current_suspend_epoch))
    };
    let (proof_epoch, sampled_suspend_epoch) = {
        let (epoch, current_suspend_epoch) = check_epochs(None)?;
        (*epoch, current_suspend_epoch)
    };
    #[cfg(test)]
    state.listener_probe_started.notify_one();
    let _owner = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = crate::timing::Span::new("listeners.lock_wait");
        state.listener_recovery_lock.lock().await
    };
    // A preceding resume may have published a healthy foreground while
    // this proof waited. Even a transient probe error would park that page.
    drop(check_epochs(Some(proof_epoch))?);
    let proxy = state.gateway_manager.fabric.get();
    let embedded = state.embedded().filter(|server| server.listener_started());
    let proxy_proof = match proxy {
        Some(fabric) if fabric.can_probe_proxy_listener() => {
            #[cfg(feature = "diagnostic-log")]
            let _timing = crate::timing::Span::new("listeners.proxy_probe");
            fabric.probe_proxy_listener().await
        }
        None => Ok(true),
        Some(_) => Ok(true),
    };
    let embedded_proof = match embedded {
        Some(server) => {
            #[cfg(feature = "diagnostic-log")]
            let _timing = crate::timing::Span::new("listeners.embedded_probe");
            server.probe_listener().await
        }
        None => Ok(true),
    };
    let proxy_restart_for_timeouts = state
        .proxy_timeouts
        .lock()
        .unwrap()
        .observe(&proxy_proof, std::time::Instant::now());
    let proxy_failed =
        classify_proxy_probe(&proxy_proof) == ProxyProof::Restart || proxy_restart_for_timeouts;
    let embedded_failed = embedded.is_some_and(|server| server.origin_unproved())
        || embedded_probe_failed(&embedded_proof);
    let proxy_unsafe = !matches!(&proxy_proof, Ok(true));
    let embedded_unsafe = embedded_failed || !matches!(&embedded_proof, Ok(true));
    if proxy_unsafe || embedded_unsafe {
        if let Some(fabric) = proxy {
            fabric.set_proxy_loopback_allowed(false);
        }
        state
            .listeners_proved
            .store(false, std::sync::atomic::Ordering::Release);
    }
    if proxy_unsafe || embedded_unsafe {
        // Reload protection belongs to a live editor. A terminated WebView
        // has no page left to show while listeners are being repaired.
        if state.has_pending_web_content_termination()
            || (park_on_failure && !state.is_non_parking_reload_active())
        {
            let failure = if proxy_unsafe {
                ListenerFailure::Proxy
            } else {
                ListenerFailure::Embedded
            };
            park_for_listener_failure(app, state, failure);
        } else if let Some(server) = state.embedded() {
            server.rotate_launcher_bearer();
        }
    }
    if embedded_failed {
        if let Some(server) = embedded {
            server.retire_unproved_origin()?;
        }
    }
    let (proxy_throttled, embedded_throttled) = {
        let mut last = state.last_listener_restart.lock().unwrap();
        let proxy_throttled = proxy_failed
            && last
                .0
                .is_some_and(|at| at.elapsed() < LISTENER_RESTART_COOLDOWN);
        let embedded_throttled = embedded_failed
            && last
                .1
                .is_some_and(|at| at.elapsed() < LISTENER_RESTART_COOLDOWN);
        let now = std::time::Instant::now();
        if proxy_failed && !proxy_throttled {
            last.0 = Some(now);
        }
        if embedded_failed && !embedded_throttled {
            last.1 = Some(now);
        }
        (proxy_throttled, embedded_throttled)
    };
    let proxy_result = match (proxy, proxy_proof) {
        (Some(_), Ok(true)) => Ok(()),
        (Some(_), _) if proxy_throttled => {
            Err("WireGuard: proxy listener recovery is already retrying".into())
        }
        (Some(fabric), _) if proxy_failed => {
            let restart = {
                #[cfg(feature = "diagnostic-log")]
                let _timing = crate::timing::Span::new("listeners.proxy_restart");
                fabric.restart_proxy_listener().await
            };
            match restart {
                Ok(()) => {
                    let reprobe = {
                        #[cfg(feature = "diagnostic-log")]
                        let _timing = crate::timing::Span::new("listeners.proxy_reprobe");
                        fabric.probe_proxy_listener().await
                    };
                    match reprobe {
                        Ok(true) => Ok(()),
                        Ok(false) => {
                            Err("WireGuard: proxy listener identity is still unproven".into())
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
                Err(error) => Err(error),
            }
        }
        (Some(_), Err(error)) => Err(format!(
            "WireGuard: proxy listener identity is unknown: {error}"
        )),
        (Some(_), Ok(false)) => unreachable!("failed proof restarts"),
        (None, _) => Ok(()),
    };
    let embedded_result = match (embedded, embedded_proof) {
        (Some(server), Ok(true)) if !embedded_failed => {
            #[cfg(feature = "diagnostic-log")]
            let _timing = crate::timing::Span::new("listeners.save_port");
            server.save_proved_port();
            Ok(())
        }
        (Some(_), _) if embedded_throttled => {
            Err("embedded listener recovery is already retrying".into())
        }
        (Some(server), _) if embedded_failed => {
            let restart = {
                #[cfg(feature = "diagnostic-log")]
                let _timing = crate::timing::Span::new("listeners.embedded_restart");
                server.restart_listener_on_fresh_port().await
            }
            // The launcher's grant follows it to the new origin.
            .and_then(|()| {
                crate::runtime_capability::mint_launcher_origin_grant(app, server.addr())
                    .map(|_| ())
            });
            match restart {
                Ok(()) => {
                    let reprobe = {
                        #[cfg(feature = "diagnostic-log")]
                        let _timing = crate::timing::Span::new("listeners.embedded_reprobe");
                        server.probe_listener().await
                    };
                    match reprobe {
                        Ok(true) => {
                            server.mark_origin_proved();
                            #[cfg(feature = "diagnostic-log")]
                            let _timing = crate::timing::Span::new("listeners.save_port");
                            server.save_proved_port();
                            Ok(())
                        }
                        Ok(false) => Err("embedded listener identity is still unproven".into()),
                        Err(error) => Err(error.to_string()),
                    }
                }
                Err(error) => Err(error),
            }
        }
        (Some(_), Err(error)) => Err(format!("embedded listener identity is unknown: {error}")),
        (Some(_), Ok(false)) => unreachable!("failed proof restarts"),
        (Some(_), Ok(true)) => Err("embedded listener origin remains unproved".into()),
        (None, _) => Ok(()),
    };
    match (proxy_result, embedded_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(proxy), Ok(())) => Err(proxy),
        (Ok(()), Err(embedded)) => Err(embedded),
        (Err(proxy), Err(embedded)) => Err(format!("{proxy}; {embedded}")),
    }?;
    if let Some(fabric) = proxy {
        crate::proxy_cache::ensure(app, state, fabric, proof_epoch).await?;
    }
    {
        let (_epoch, _) = check_epochs(Some(proof_epoch))?;
        if let Some(fabric) = proxy {
            fabric
                .cache_ready
                .store(true, std::sync::atomic::Ordering::Release);
            fabric.set_proxy_loopback_allowed(true);
        }
        // Publish readiness before looking for a committed unavailable page.
        state.listeners_proved.store(true, SeqCst);
    }
    reopen_parked_launcher(app, state);

    // Sample committed remote page and transport generations outside
    // `recovery_event_lock` so lock ordering remains acyclic.
    let remote_target = resolve_committed_remote_target(app, state);
    let sampled_proxy_gen = proxy.map_or(0, |fabric| fabric.proxy_listener_generation());
    let sampled_ingress_instance = match &remote_target {
        Some(CommittedRemoteTarget::Gateway { id, origin }) => {
            proxy.and_then(|fabric| fabric.target_ingress_instance(id, origin))
        }
        _ => None,
    };

    enum ListenerReadyAction {
        SuspendedRecorded,
        Emit { emit_page_ready: bool },
    }

    let action = {
        let _events = state
            .recovery_event_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let suspended = state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire);
        let committed_gen = state.committed_gen();
        let mut transport = state
            .main_transport_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if suspended {
            if let (Some(target), Some(st)) = (remote_target.as_ref(), transport.as_mut()) {
                if transport_matches_committed_target(st, committed_gen, target) {
                    let mut transport_advanced = false;
                    if sampled_proxy_gen > st.proxy_generation {
                        st.proxy_generation = sampled_proxy_gen;
                        transport_advanced = true;
                    }
                    if let Some(new_inst) = sampled_ingress_instance {
                        let ingress_advanced = match st.ingress_instance {
                            Some(old) => new_inst > old,
                            None => matches!(
                                st.target,
                                crate::state::PageTransportTarget::Gateway { .. }
                            ),
                        };
                        if ingress_advanced {
                            st.ingress_instance = Some(new_inst);
                            transport_advanced = true;
                        }
                    }
                    let fallback_replaced = proxy_failed && proxy.is_none();
                    if transport_advanced
                        || (fallback_replaced
                            && st.ready_replacement_generation == st.acknowledged_generation)
                    {
                        st.ready_replacement_generation =
                            st.ready_replacement_generation.saturating_add(1);
                        st.latest_ready_sequence = None;
                    } else if matches!(target, CommittedRemoteTarget::DirectRemote { .. })
                        && (embedded_failed || proxy_failed)
                    {
                        // Retain an owed non-replacement clear so foreground
                        // resume dismisses DisconnectOverlay on a direct page
                        // after embedded-only repair while suspended.
                        st.pending_ready_clear = true;
                    }
                }
            }
            ListenerReadyAction::SuspendedRecorded
        } else {
            let (advanced, owed, pending_clear) =
                match (remote_target.as_ref(), transport.as_ref()) {
                    (Some(target), Some(st))
                        if transport_matches_committed_target(st, committed_gen, target) =>
                    {
                        let proxy_advanced = sampled_proxy_gen > st.proxy_generation;
                        let ingress_advanced = sampled_ingress_instance.is_some_and(|new_inst| {
                            match st.ingress_instance {
                                Some(old) => new_inst > old,
                                None => matches!(
                                    st.target,
                                    crate::state::PageTransportTarget::Gateway { .. }
                                ),
                            }
                        });
                        (
                            proxy_advanced || ingress_advanced,
                            st.ready_replacement_generation > st.acknowledged_generation,
                            st.pending_ready_clear,
                        )
                    }
                    _ => (false, false, false),
                };
            let emit_page_ready = match remote_target.as_ref() {
                Some(CommittedRemoteTarget::Gateway { .. }) => {
                    proxy_failed || advanced || owed || pending_clear
                }
                Some(CommittedRemoteTarget::DirectRemote { .. }) => {
                    proxy_failed || embedded_failed || advanced || owed || pending_clear
                }
                None => false,
            };
            ListenerReadyAction::Emit { emit_page_ready }
        }
    };

    if let ListenerReadyAction::Emit { emit_page_ready } = action {
        let replaced = proxy_failed || embedded_failed;
        emit_recovery_state(
            app,
            state,
            RecoveryPhase::ListenersReady,
            RecoveryImpact::Listeners {
                proxy: proxy_failed,
                embedded: embedded_failed,
            },
            None,
            replaced,
            Some(RecoveryEventFence::SuspendEpoch(sampled_suspend_epoch)),
        )
        .await;
        if emit_page_ready {
            let fallback_replaced = proxy_failed && proxy.is_none();
            match remote_target {
                Some(CommittedRemoteTarget::Gateway { id, origin }) => {
                    emit_recovery_state(
                        app,
                        state,
                        RecoveryPhase::Ready,
                        RecoveryImpact::Gateway {
                            id: &id,
                            origin: Some(&origin),
                        },
                        None,
                        fallback_replaced,
                        Some(RecoveryEventFence::SuspendEpoch(sampled_suspend_epoch)),
                    )
                    .await;
                }
                Some(CommittedRemoteTarget::DirectRemote { id, origin }) => {
                    emit_recovery_state(
                        app,
                        state,
                        RecoveryPhase::Ready,
                        RecoveryImpact::DirectRemote {
                            id: &id,
                            origin: &origin,
                        },
                        None,
                        fallback_replaced,
                        Some(RecoveryEventFence::SuspendEpoch(sampled_suspend_epoch)),
                    )
                    .await;
                }
                None => {}
            }
        }
    }
    Ok(())
}

pub(crate) fn reopen_parked_launcher<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
) {
    let Some(ticket) = state.parked_launcher_ticket() else {
        return;
    };
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let reopen = move |state: &crate::AppState| {
        if !state.webview_transport_ready() {
            return;
        }
        if let Err(error) = navigate_main_to_launcher_with_claim(
            window.app_handle(),
            &window,
            state,
            crate::state::NavigationClaim::Exact(ticket),
        ) {
            tracing::warn!(%error, "leaving Computers error page failed");
        }
    };
    if let Some(state_arc) = app.try_state::<Arc<crate::AppState>>() {
        let state_for_ui = Arc::clone(state_arc.inner());
        if let Err(error) = app.run_on_main_thread(move || reopen(&state_for_ui)) {
            tracing::warn!(%error, "scheduling return from Computers error page failed");
        }
    } else {
        reopen(state);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListenerFailure {
    Embedded,
    Proxy,
    ProxyCache,
}

pub(crate) fn park_for_listener_failure<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    failure: ListenerFailure,
) {
    if let Some(server) = state.embedded() {
        server.rotate_launcher_bearer();
    }
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let park_on_ui = move |window: &tauri::WebviewWindow<R>, state: &crate::AppState| {
        // A queued park can outlive the failure. While the cache is missing,
        // even a concurrent reload must give way to the unavailable page.
        let terminated = state.has_pending_web_content_termination();
        if state.webview_transport_ready()
            || (!terminated
                && failure != ListenerFailure::ProxyCache
                && state.is_non_parking_reload_active())
        {
            return;
        }
        let remote_page = state
            .committed_url()
            .or_else(|| window.url().ok())
            .is_some_and(|url| crate::is_remote_devserver_page(state, &url));
        if failure != ListenerFailure::Embedded || !remote_page || terminated {
            crate::show_computers_unavailable_on_ui_thread(window, state);
        }
    };
    if let Some(state_arc) = app.try_state::<Arc<crate::AppState>>() {
        let state_for_ui = Arc::clone(state_arc.inner());
        let window_for_ui = window.clone();
        let ui_closure = move || {
            park_on_ui(&window_for_ui, &state_for_ui);
        };
        #[cfg(test)]
        let scheduled = {
            let hook = state.main_thread_dispatch_hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(Box::new(ui_closure))
            } else {
                app.run_on_main_thread(ui_closure)
                    .map_err(|err| err.to_string())
            }
        };
        #[cfg(not(test))]
        let scheduled = app
            .run_on_main_thread(ui_closure)
            .map_err(|err| err.to_string());
        if let Err(error) = scheduled {
            tracing::warn!(%error, "scheduling listener-failure park on main thread failed");
            park_on_ui(&window, state);
        }
    } else {
        park_on_ui(&window, state);
    }
}

fn retry_listeners<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
    expected_suspend_epoch: u64,
    require_foreground: bool,
    command_superseded: Option<&std::sync::atomic::AtomicBool>,
    pause_polls: bool,
) -> bool {
    enum RetryDecision {
        Stale,
        AlreadyRunning(CancellationToken),
        Spawned(CancellationToken),
    }

    let generation = ticket.unwrap_or(expected_suspend_epoch);
    let decision = {
        let _events = state.recovery_event_lock.lock().unwrap();
        if (require_foreground
            && state
                .mobile_suspended
                .load(std::sync::atomic::Ordering::Acquire))
            || state
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != expected_suspend_epoch
            || state
                .gateway_manager
                .fabric
                .get()
                .zip(ticket)
                .is_some_and(|(fabric, ticket)| fabric.resume_ticket() != ticket)
            || command_superseded.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire))
        {
            RetryDecision::Stale
        } else {
            let mut slot = state.listener_recovery.lock().unwrap();
            if let Some((old, cancel)) = slot.as_ref() {
                if *old == generation && !cancel.is_cancelled() {
                    RetryDecision::AlreadyRunning(cancel.clone())
                } else {
                    if let Some((_, old)) = slot.take() {
                        old.cancel();
                    }
                    let cancel = CancellationToken::new();
                    *slot = Some((generation, cancel.clone()));
                    RetryDecision::Spawned(cancel)
                }
            } else {
                let cancel = CancellationToken::new();
                *slot = Some((generation, cancel.clone()));
                RetryDecision::Spawned(cancel)
            }
        }
    };
    // Serialize token check and poll pause under gateway_manager.state outside
    // recovery_event_lock so a stale retry cannot re-pause polls after a
    // concurrent foreground resume cancels this token and unpauses polls.
    if pause_polls {
        match &decision {
            RetryDecision::AlreadyRunning(token) | RetryDecision::Spawned(token) => {
                crate::gateway::pause_polls_if_token_active(state, token);
            }
            RetryDecision::Stale => {}
        }
    }
    let cancel = match decision {
        RetryDecision::Stale => return false,
        RetryDecision::AlreadyRunning(_) => return true,
        RetryDecision::Spawned(cancel) => cancel,
    };
    let app = app.clone();
    let state = Arc::clone(state);
    tauri::async_runtime::spawn(async move {
        let is_stale = || {
            cancel.is_cancelled()
                || (require_foreground
                    && state
                        .mobile_suspended
                        .load(std::sync::atomic::Ordering::Acquire))
                || state
                    .suspend_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    != expected_suspend_epoch
                || state
                    .gateway_manager
                    .fabric
                    .get()
                    .zip(ticket)
                    .is_some_and(|(fabric, ticket)| fabric.resume_ticket() != ticket)
        };
        let mut delay = RECOVERY_INITIAL_BACKOFF;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            if is_stale() {
                break;
            }
            match restart_listeners_for_epoch_inner(
                &app,
                &state,
                Some(expected_suspend_epoch),
                true,
            )
            .await
            {
                Ok(()) if !is_stale() => {
                    let outcome = complete_foreground_resume_with_epoch(
                        &app,
                        &state,
                        ticket,
                        Some(expected_suspend_epoch),
                    )
                    .await;
                    if matches!(outcome, ResumeOutcome::Superseded)
                        || !state.is_computers_error_page()
                    {
                        break;
                    }
                    delay = (delay * 2).min(RECOVERY_MAX_BACKOFF);
                }
                Ok(()) => break,
                Err(error) => {
                    if is_stale() {
                        break;
                    }
                    tracing::warn!(%error, "mobile loopback listeners still unavailable");
                    emit_recovery_state(
                        &app,
                        &state,
                        RecoveryPhase::Retrying,
                        RecoveryImpact::CurrentPage,
                        Some(&error),
                        false,
                        Some(RecoveryEventFence::SuspendEpoch(expected_suspend_epoch)),
                    )
                    .await;
                    delay = (delay * 2).min(RECOVERY_MAX_BACKOFF);
                }
            }
        }
    });
    true
}

pub(crate) fn schedule_listener_recovery<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(state) = app.try_state::<Arc<crate::AppState>>() else {
        return;
    };
    let suspend_epoch = state
        .suspend_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let ticket = state
        .gateway_manager
        .fabric
        .get()
        .map(|fabric| fabric.resume_ticket());
    retry_listeners(
        app,
        state.inner(),
        ticket,
        suspend_epoch,
        false,
        None,
        false,
    );
}

/// Complete the foreground lifecycle transition: reconcile WireGuard gateways,
/// release the global suspend epoch if still current, and immediately resync
/// gateway roster and connected-devserver polls.
#[cfg(test)]
pub(crate) async fn complete_foreground_resume<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
) -> ResumeOutcome {
    complete_foreground_resume_with_epoch(app, state, ticket, None).await
}

async fn complete_foreground_resume_with_epoch<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
    expected_suspend_epoch: Option<u64>,
) -> ResumeOutcome {
    match complete_foreground_resume_inner(
        app,
        state,
        ticket,
        expected_suspend_epoch,
        &RecoveryScope::All,
        false,
        None,
        true,
    )
    .await
    {
        ForegroundResumeInner::Complete(_) => ResumeOutcome::Complete,
        ForegroundResumeInner::Superseded(_) => ResumeOutcome::Superseded,
        ForegroundResumeInner::RecoveryFailed(error) => ResumeOutcome::RecoveryFailed(error),
    }
}

async fn flush_foreground_ready_if_needed<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    scope: &RecoveryScope,
    started_jobs: &[StartedRecoveryJob],
    epoch: Option<u64>,
    active_suspend_epoch: u64,
) {
    let Some(remote_target) = resolve_committed_remote_target(app, state) else {
        return;
    };
    let proxy = state.gateway_manager.fabric.get();
    let sampled_proxy_gen = proxy.map_or(0, |fabric| fabric.proxy_listener_generation());
    let sampled_ingress_instance = match &remote_target {
        CommittedRemoteTarget::Gateway { id, origin } => {
            proxy.and_then(|fabric| fabric.target_ingress_instance(id, origin))
        }
        CommittedRemoteTarget::DirectRemote { .. } => None,
    };
    let (owed, proxy_advanced, ingress_advanced, pending_clear) = {
        let _events = state
            .recovery_event_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let committed_gen = state.committed_gen();
        let transport = state
            .main_transport_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match transport.as_ref() {
            Some(st) if transport_matches_committed_target(st, committed_gen, &remote_target) => {
                let owed = st.ready_replacement_generation > st.acknowledged_generation;
                let proxy_advanced = sampled_proxy_gen > st.proxy_generation;
                let ingress_advanced =
                    sampled_ingress_instance.is_some_and(|new_inst| match st.ingress_instance {
                        Some(old) => new_inst > old,
                        None => {
                            matches!(st.target, crate::state::PageTransportTarget::Gateway { .. })
                        }
                    });
                (
                    owed,
                    proxy_advanced,
                    ingress_advanced,
                    st.pending_ready_clear,
                )
            }
            _ => (false, false, false, false),
        }
    };
    let fence = Some(RecoveryEventFence::Foreground {
        epoch,
        suspend_epoch: active_suspend_epoch,
    });
    match remote_target {
        CommittedRemoteTarget::DirectRemote { id, origin } => {
            let scope_covers_direct =
                matches!(scope, RecoveryScope::All | RecoveryScope::ListenersOnly(_));
            if scope_covers_direct
                && (owed
                    || proxy_advanced
                    || pending_clear
                    || matches!(scope, RecoveryScope::ListenersOnly(_)))
            {
                emit_recovery_state(
                    app,
                    state,
                    RecoveryPhase::Ready,
                    RecoveryImpact::DirectRemote {
                        id: &id,
                        origin: &origin,
                    },
                    None,
                    false,
                    fence,
                )
                .await;
            }
        }
        CommittedRemoteTarget::Gateway { id, origin } => {
            let has_started_job = started_jobs.iter().any(|job| job.gateway_id == id);
            if !has_started_job && (owed || proxy_advanced || ingress_advanced || pending_clear) {
                emit_recovery_state(
                    app,
                    state,
                    RecoveryPhase::Ready,
                    RecoveryImpact::Gateway {
                        id: &id,
                        origin: Some(&origin),
                    },
                    None,
                    false,
                    fence,
                )
                .await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn complete_foreground_resume_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
    expected_suspend_epoch: Option<u64>,
    scope: &RecoveryScope,
    from_command: bool,
    command_superseded: Option<&std::sync::atomic::AtomicBool>,
    park_on_failure: bool,
) -> ForegroundResumeInner {
    let expected_before_resume = expected_suspend_epoch.unwrap_or_else(|| {
        state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
    });
    let target_suspend_epoch = expected_before_resume & !1;
    let active_suspend_epoch = if from_command {
        expected_before_resume
    } else {
        target_suspend_epoch
    };
    let epoch = ticket.map(|ticket| ticket & !1);
    if (from_command
        && state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire))
        || state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != expected_before_resume
        || state
            .gateway_manager
            .fabric
            .get()
            .zip(ticket)
            .is_some_and(|(fabric, ticket)| fabric.resume_ticket() != ticket)
    {
        return ForegroundResumeInner::Superseded(
            "mobile recovery was superseded by another background transition".into(),
        );
    }
    if let Err(error) =
        restart_listeners_for_epoch_inner(app, state, Some(expected_before_resume), park_on_failure)
            .await
    {
        if !retry_listeners(
            app,
            state,
            ticket,
            expected_before_resume,
            from_command,
            command_superseded,
            true,
        ) {
            let background_transition = (from_command
                && state
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire))
                || state
                    .suspend_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    != expected_before_resume
                || state
                    .gateway_manager
                    .fabric
                    .get()
                    .zip(ticket)
                    .is_some_and(|(fabric, ticket)| fabric.resume_ticket() != ticket);
            return ForegroundResumeInner::Superseded(if background_transition {
                "mobile recovery was superseded by another background transition".into()
            } else {
                "mobile recovery was superseded by page navigation".into()
            });
        }
        #[cfg(test)]
        {
            let barrier = state
                .pre_wait_barriers
                .lock()
                .unwrap()
                .remove("after-retry-listeners-spawn");
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
        }
        emit_recovery_state(
            app,
            state,
            RecoveryPhase::Retrying,
            RecoveryImpact::CurrentPage,
            Some(&error),
            false,
            Some(RecoveryEventFence::SuspendEpoch(expected_before_resume)),
        )
        .await;
        return ForegroundResumeInner::RecoveryFailed(error);
    }
    if (from_command
        && state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire))
        || state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != expected_before_resume
        || state
            .gateway_manager
            .fabric
            .get()
            .zip(ticket)
            .is_some_and(|(fabric, ticket)| fabric.resume_ticket() != ticket)
    {
        return ForegroundResumeInner::Superseded(
            "mobile recovery was superseded by another background transition".into(),
        );
    }
    if let (Some(fabric), Some(ticket)) = (state.gateway_manager.fabric.get(), ticket) {
        if !fabric.resume(ticket) {
            return ForegroundResumeInner::Superseded(
                "mobile recovery was superseded by another background transition".into(),
            );
        }
    }
    let registration = if from_command {
        if let RecoveryScope::Gateway { id, origin } = scope {
            let current = verified_current_gateway_origin(app, state);
            if current
                .as_ref()
                .is_none_or(|(gw, cur_origin)| gw != id || cur_origin != origin)
            {
                return ForegroundResumeInner::Superseded(
                    "mobile recovery was superseded by page navigation".into(),
                );
            }
        }
        #[cfg(test)]
        {
            let barrier = state
                .pre_wait_barriers
                .lock()
                .unwrap()
                .remove("after-resume-page-check");
            if let Some(barrier) = barrier {
                barrier.hit().await;
            }
        }
        let _events = state.recovery_event_lock.lock().unwrap();
        if state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
            || state
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != active_suspend_epoch
            || state
                .gateway_manager
                .fabric
                .get()
                .zip(epoch)
                .is_some_and(|(fabric, epoch)| fabric.resume_ticket() != epoch)
        {
            return ForegroundResumeInner::Superseded(
                "mobile recovery was superseded by another background transition".into(),
            );
        }
        if command_superseded.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) {
            return ForegroundResumeInner::Superseded(
                "mobile recovery was superseded by page navigation".into(),
            );
        }
        state.cancel_listener_recovery();
        state.clear_non_parking_reload_for_operation(active_suspend_epoch, epoch, None, None);
        None
    } else {
        let _events = state.recovery_event_lock.lock().unwrap();
        if state
            .suspend_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != expected_before_resume
            || state
                .gateway_manager
                .fabric
                .get()
                .zip(epoch)
                .is_some_and(|(fabric, epoch)| fabric.resume_ticket() != epoch)
        {
            return ForegroundResumeInner::Superseded(
                "mobile recovery was superseded by another background transition".into(),
            );
        }
        // A termination callback may see the foreground as soon as suspension
        // clears, before Connecting is emitted or the first worker exists.
        let registration = GatewayRegistration::begin(state, target_suspend_epoch);
        state
            .suspend_epoch
            .store(target_suspend_epoch, std::sync::atomic::Ordering::Release);
        state
            .mobile_suspended
            .store(false, std::sync::atomic::Ordering::Release);
        state.cancel_listener_recovery();
        state.clear_non_parking_reload_for_operation(target_suspend_epoch, epoch, None, None);
        Some(registration)
    };
    emit_recovery_state(
        app,
        state,
        RecoveryPhase::Connecting,
        RecoveryImpact::CurrentPage,
        None,
        false,
        Some(RecoveryEventFence::Foreground {
            epoch,
            suspend_epoch: active_suspend_epoch,
        }),
    )
    .await;
    let recovery = start_wireguard_recovery_scoped(
        app,
        state,
        ticket,
        active_suspend_epoch,
        scope,
        from_command,
        command_superseded,
    )
    .await;
    let foreground_superseded = || -> bool {
        if state
            .mobile_suspended
            .load(std::sync::atomic::Ordering::Acquire)
            || state
                .suspend_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != active_suspend_epoch
        {
            return true;
        }
        if let (Some(fabric), Some(epoch)) = (state.gateway_manager.fabric.get(), epoch) {
            if fabric.resume_ticket() != epoch {
                return true;
            }
        }
        false
    };
    match recovery {
        Err(StartRecoveryError::Superseded(msg)) => ForegroundResumeInner::Superseded(msg),
        Ok(started_jobs) => {
            drop(registration);
            if foreground_superseded() {
                return ForegroundResumeInner::Superseded(
                    "mobile recovery was superseded by another background transition".into(),
                );
            }
            // Public identity polling also serves gateways without WireGuard.
            if !crate::gateway::unpause_polls_if_foreground(state, active_suspend_epoch, epoch) {
                return ForegroundResumeInner::Superseded(
                    "mobile recovery was superseded by another background transition".into(),
                );
            }
            crate::gateway::resync_roster_polls(app, state);
            crate::resync_rostered_devserver_polls(state);
            flush_foreground_ready_if_needed(
                app,
                state,
                scope,
                &started_jobs,
                epoch,
                active_suspend_epoch,
            )
            .await;
            crate::reload_terminated_main_after_resume(app, state).await;
            ForegroundResumeInner::Complete(started_jobs)
        }
        Err(StartRecoveryError::Failed(error)) => {
            if foreground_superseded() {
                return ForegroundResumeInner::Superseded(
                    "mobile recovery was superseded by another background transition".into(),
                );
            }
            if !crate::gateway::unpause_polls_if_foreground(state, active_suspend_epoch, epoch) {
                return ForegroundResumeInner::Superseded(
                    "mobile recovery was superseded by another background transition".into(),
                );
            }
            crate::gateway::resync_roster_polls(app, state);
            crate::resync_rostered_devserver_polls(state);
            tracing::warn!(%error, "foreground WireGuard recovery could not start");
            emit_recovery_state(
                app,
                state,
                RecoveryPhase::Retrying,
                RecoveryImpact::CurrentPage,
                Some(&error),
                false,
                Some(RecoveryEventFence::Foreground {
                    epoch,
                    suspend_epoch: active_suspend_epoch,
                }),
            )
            .await;
            if let Some(id) = committed_gateway_id_for_main(app, state) {
                crate::fallback_terminated_main_to_computers(app, state, &id).await;
            } else {
                crate::reload_terminated_main_after_resume(app, state).await;
            }
            ForegroundResumeInner::RecoveryFailed(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_probe_result_classification_covers_owner_contract() {
        use std::io::ErrorKind;

        assert_eq!(classify_proxy_probe(&Ok(true)), ProxyProof::Proved);
        assert_eq!(classify_proxy_probe(&Ok(false)), ProxyProof::Restart);
        for kind in [ErrorKind::WouldBlock, ErrorKind::TimedOut, ErrorKind::Other] {
            assert_eq!(
                classify_proxy_probe(&Err(std::io::Error::from(kind))),
                ProxyProof::Unknown,
                "{kind:?}"
            );
        }
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
        ] {
            assert_eq!(
                classify_proxy_probe(&Err(std::io::Error::from(kind))),
                ProxyProof::Restart,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn three_spaced_proxy_timeouts_trigger_rebind_and_other_answers_reset_count() {
        use std::io::ErrorKind;

        let timeout = || Err(std::io::Error::from(ErrorKind::TimedOut));
        let mut tracker = ProxyTimeoutTracker::default();
        let start = std::time::Instant::now();
        assert!(!tracker.observe(&timeout(), start));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(500)));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(1100)));
        assert!(!tracker.observe(
            &Err(std::io::Error::from(ErrorKind::WouldBlock)),
            start + Duration::from_millis(1200)
        ));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(2200)));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(3300)));
        assert!(tracker.observe(&timeout(), start + Duration::from_millis(4400)));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(5500)));
    }

    async fn proxy_loopback_status(
        fabric: &crate::wireguard::Fabric,
        target: std::net::SocketAddr,
    ) -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mut client = tokio::net::TcpStream::connect(fabric.address())
            .await
            .unwrap();
        client
            .write_all(
                format!(
                    "GET http://{target}/ HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n", fabric.proxy_client().authorization()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut status_line = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::io::BufReader::new(client).read_line(&mut status_line),
        )
        .await
        .expect("proxy response timed out")
        .expect("proxy closed before a status line");
        status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse()
            .expect("numeric HTTP status")
    }

    #[tokio::test]
    async fn proxy_loopback_gate_follows_boot_proof_and_suspend() {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = target.accept().await.unwrap();
                let mut request = [0; 256];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::Fabric::bind_for_mobile().await.unwrap();
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 403);
        restart_listeners(app.handle(), &state).await.unwrap();
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 200);
        suspend_mobile(app.handle()).unwrap();
        assert!(!state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 403);
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 200);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn superseded_foreground_resume_preserves_live_listeners_and_main() {
        use std::io::ErrorKind;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::Fabric::bind_for_mobile().await.unwrap();
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let page: url::Url = "https://resume.example.test/notes".parse().unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", page.as_str());
        state.set_committed_url_for_test(Some(page.clone()));

        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(ticket.suspend_epoch & 1, 1);
        fabric.queue_proxy_probe_for_test(Ok(true));
        fabric.queue_proxy_probe_for_test(Err(ErrorKind::WouldBlock));

        // Queue both proofs in FIFO order while the ticket is still current.
        let owner = state.listener_recovery_lock.lock().await;
        let queue_resume = || {
            let handle = app.handle().clone();
            tokio::spawn(async move { complete_mobile_foreground_resume(&handle, ticket).await })
        };
        let wait_for_probe = || async {
            tokio::time::timeout(
                Duration::from_secs(2),
                state.listener_probe_started.notified(),
            )
            .await
            .expect("resume reached listener lock");
        };
        let first = queue_resume();
        wait_for_probe().await;
        let second = queue_resume();
        wait_for_probe().await;
        drop(owner);
        assert_eq!(first.await.unwrap().unwrap(), ResumeOutcome::Complete);
        assert_eq!(second.await.unwrap().unwrap(), ResumeOutcome::Superseded);
        assert!(state.listeners_proved.load(SeqCst));
        assert_eq!(main.url().unwrap(), page);
        assert_eq!(
            fabric.probe_proxy_listener().await.unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "the superseded resume must not consume another probe"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let router = axum::Router::new().fallback(|| async { "alive" });
            axum::serve(listener, router).await.unwrap();
        });
        assert_eq!(proxy_loopback_status(&fabric, addr).await, 200);
        server.abort();
    }

    #[tokio::test]
    async fn proxy_restart_requires_a_second_identity_proof() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;

        for (post_restart, expected) in [
            (Ok(false), "identity is still unproven"),
            (Err(ErrorKind::WouldBlock), "operation would block"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )));
            let state = Arc::new(crate::AppState::with_store(store));
            let fabric = crate::wireguard::Fabric::bind_for_mobile().await.unwrap();
            state
                .gateway_manager
                .fabric
                .set(Arc::clone(&fabric))
                .ok()
                .unwrap();
            let app = crate::runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));
            fabric.queue_proxy_probe_for_test(Ok(false));
            fabric.queue_proxy_probe_for_test(post_restart);

            let error = restart_listeners(app.handle(), &state).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(state.last_listener_restart.lock().unwrap().0.is_some());
            assert!(!state.listeners_proved.load(Ordering::Acquire));
            assert_eq!(
                proxy_loopback_status(&fabric, "127.0.0.1:9".parse().unwrap()).await,
                403
            );
            assert!(fabric.probe_proxy_listener().await.unwrap());
        }
    }

    #[tokio::test]
    async fn unknown_proxy_proof_parks_remote_page_and_recovery_reopens_launcher() {
        use std::io::ErrorKind;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://proxy.example.test/notes";
        let main = crate::runtime_capability::tests::window_at(&app, "main", remote);
        state.set_committed_last_remote_origin(Some((
            "https://proxy.example.test".into(),
            "gw:proxy:alice:devserver".into(),
        )));
        app.manage(Arc::clone(&state));

        for kind in [ErrorKind::WouldBlock, ErrorKind::Other] {
            fabric.queue_proxy_probe_for_test(Err(kind));
            assert!(restart_listeners(app.handle(), &state).await.is_err());
            assert_eq!(main.url().unwrap().scheme(), "data");
            assert!(state.last_listener_restart.lock().unwrap().0.is_none());
            assert!(!state
                .listeners_proved
                .load(std::sync::atomic::Ordering::Acquire));
            let mut connection = tokio::net::TcpStream::connect(fabric.address())
                .await
                .unwrap();
            connection
                .write_all(
                    format!(
                        "GET http://{}/ HTTP/1.1\r\nProxy-Authorization: {}\r\nHost: {}\r\nConnection: close\r\n\r\n",
                        state.embedded().unwrap().addr(),
                        fabric.proxy_client().authorization(),
                        state.embedded().unwrap().addr()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = [0u8; 256];
            let size = tokio::time::timeout(Duration::from_secs(2), connection.read(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert!(std::str::from_utf8(&response[..size])
                .unwrap()
                .starts_with("HTTP/1.1 403"));
        }

        fabric.queue_proxy_probe_for_test(Ok(true));
        restart_listeners(app.handle(), &state).await.unwrap();
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
        assert!(state
            .listeners_proved
            .load(std::sync::atomic::Ordering::Acquire));
        assert!(state.last_listener_restart.lock().unwrap().0.is_none());
    }

    #[tokio::test]
    async fn third_proxy_timeout_attempts_rebind_and_keeps_failed_proof_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        *state.proxy_timeouts.lock().unwrap() = ProxyTimeoutTracker {
            count: 2,
            last: Some(std::time::Instant::now() - Duration::from_secs(2)),
        };
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::TimedOut));

        let result = restart_listeners(app.handle(), &state).await;
        assert!(state.last_listener_restart.lock().unwrap().0.is_some());
        match result {
            Ok(()) => {
                assert!(fabric.probe_proxy_listener().await.unwrap());
                assert!(state
                    .listeners_proved
                    .load(std::sync::atomic::Ordering::Acquire));
            }
            Err(error) => {
                assert!(
                    error.contains("local proxy port") && error.contains("taken"),
                    "{error}"
                );
                assert!(!state
                    .listeners_proved
                    .load(std::sync::atomic::Ordering::Acquire));
            }
        }
    }

    #[tokio::test]
    async fn proxy_restart_cooldown_does_not_skip_a_failed_embedded_listener() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let prior_proxy_restart = std::time::Instant::now();
        state.last_listener_restart.lock().unwrap().0 = Some(prior_proxy_restart);
        fabric.queue_proxy_probe_for_test(Ok(false));
        state
            .embedded()
            .unwrap()
            .fail_next_probe_for_test(std::io::ErrorKind::TimedOut);

        let error = restart_listeners(app.handle(), &state).await.unwrap_err();

        assert!(error.contains("proxy listener recovery is already retrying"));
        let last = state.last_listener_restart.lock().unwrap();
        assert_eq!(last.0, Some(prior_proxy_restart));
        assert!(last.1.is_some(), "embedded rebind must still be attempted");
    }

    #[test]
    fn recovery_events_have_the_full_field_set_in_every_phase() {
        let expected = std::collections::BTreeSet::from([
            "phase",
            "sequence",
            "affectsCurrentPage",
            "gatewayId",
            "error",
            "replaced",
            "replacementGeneration",
        ]);
        for phase in [
            RecoveryPhase::Connecting,
            RecoveryPhase::Retrying,
            RecoveryPhase::ListenersReady,
            RecoveryPhase::Ready,
        ] {
            let event = recovery_event(
                phase,
                7,
                RecoveryImpact::CurrentPage,
                false,
                None,
                false,
                None,
            );
            let keys = event
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(keys, expected, "{}", phase.as_str());
            assert_eq!(event["phase"], phase.as_str());
            assert_eq!(event["sequence"], 7);
            assert!(event["gatewayId"].is_null());
            assert!(event["error"].is_null());
            assert!(event["replacementGeneration"].is_null());
        }
        let ready_replaced = recovery_event(
            RecoveryPhase::Ready,
            8,
            RecoveryImpact::CurrentPage,
            true,
            None,
            true,
            Some(3),
        );
        assert_eq!(ready_replaced["replacementGeneration"], 3);
        let listeners_replaced = recovery_event(
            RecoveryPhase::ListenersReady,
            9,
            RecoveryImpact::CurrentPage,
            true,
            None,
            true,
            Some(3),
        );
        assert!(listeners_replaced["replacementGeneration"].is_null());
    }

    /// Every recovery state from now on, emitted or held back: what the
    /// workers report, whatever page `"main"` shows.
    fn tap_recovery_events(
        state: &crate::AppState,
    ) -> tokio::sync::mpsc::UnboundedReceiver<serde_json::Value> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *state.recovery_event_tap.lock().unwrap() = Some(tx);
        rx
    }

    /// The recovery state names a gateway and its error, so it goes only to
    /// a page it affects: the launcher hears its own listeners' recovery and
    /// not another gateway's.
    #[tokio::test]
    async fn recovery_state_reaches_only_a_page_it_affects() {
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let _main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Retrying,
            RecoveryImpact::Gateway {
                id: "gw-other",
                origin: None,
            },
            Some("handshake to gw-other failed"),
            false,
            None,
        )
        .await;
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Connecting,
            RecoveryImpact::CurrentPage,
            None,
            false,
            None,
        )
        .await;
        let heard = heard.lock().unwrap();
        assert_eq!(heard.len(), 1, "only what affects the launcher: {heard:?}");
        assert_eq!(heard[0]["affectsCurrentPage"], true);
        assert!(heard[0]["gatewayId"].is_null());
    }

    #[tokio::test]
    async fn concurrent_recovery_events_arrive_in_sequence_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let mut rx = tap_recovery_events(&state);
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let app = app.handle().clone();
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                emit_recovery_state(
                    &app,
                    &state,
                    RecoveryPhase::Connecting,
                    RecoveryImpact::CurrentPage,
                    None,
                    false,
                    None,
                )
                .await;
            }));
        }
        barrier.wait().await;
        for task in tasks {
            task.await.unwrap();
        }
        let received = tokio::time::timeout(Duration::from_secs(2), async {
            [
                rx.recv().await.unwrap()["sequence"].as_u64().unwrap(),
                rx.recv().await.unwrap()["sequence"].as_u64().unwrap(),
            ]
        })
        .await
        .expect("both recovery events arrive");
        assert_eq!(received, [1, 2]);
    }

    #[tokio::test]
    async fn recover_now_coalesces_concurrent_invokes() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let gate = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&gate));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://alice--aaaa.proxy.example/notes";
        let window = crate::runtime_capability::tests::window_at(&app, "main", remote);
        state.set_committed_last_remote_origin(Some((
            "https://alice--aaaa.proxy.example".into(),
            "direct-devserver".into(),
        )));
        app.manage(Arc::clone(&state));
        let release = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while state.recovery_runs.load(Ordering::Relaxed) == 0 {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "recovery worker did not start"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                gate.notify_one();
            }
        });
        let (first, second, released) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                mobile_recover_connection(app.handle().clone(), window.clone(), app.state()),
                mobile_recover_connection(app.handle().clone(), window.clone(), app.state()),
                release,
            )
        })
        .await
        .expect("coalesced recovery calls must finish together");
        released.unwrap();
        assert_eq!(first, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(second, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(
            serde_json::to_value(RecoveryCommandResult::recovered()).unwrap(),
            serde_json::json!({"outcome":"recovered"})
        );
        assert_eq!(
            serde_json::to_value(RecoveryCommandResult::too_soon()).unwrap(),
            serde_json::json!({"outcome":"tooSoon"})
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::too_soon())
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn different_page_scopes_recover_while_the_first_is_in_flight() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let gate = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&gate));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let first_url = "https://first.example.test/page";
        let second_url = "https://second.example.test/page";
        let window = crate::runtime_capability::tests::window_at(&app, "main", first_url);
        state.set_committed_last_remote_origin(Some((
            "https://first.example.test".into(),
            "direct-first".into(),
        )));
        app.manage(Arc::clone(&state));

        let first = mobile_recover_connection(app.handle().clone(), window.clone(), app.state());
        let second = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while state.recovery_runs.load(Ordering::Acquire) < 1 {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "first recovery never started"
                );
                tokio::task::yield_now().await;
            }
            window.navigate(second_url.parse().unwrap()).unwrap();
            state.set_committed_last_remote_origin(Some((
                "https://second.example.test".into(),
                "direct-second".into(),
            )));
            let second = mobile_recover_connection(app.handle().clone(), window, app.state());
            let release = async {
                while state.recovery_runs.load(Ordering::Acquire) < 2 {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "second scope was blocked"
                    );
                    tokio::task::yield_now().await;
                }
                gate.notify_one();
                gate.notify_one();
            };
            let (answer, ()) = tokio::join!(second, release);
            answer
        };
        let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(first, second)
        })
        .await
        .expect("both independent scopes must finish");
        assert_eq!(first, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(second, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(state.recovery_runs.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn web_content_termination_after_resume_bounds_an_already_running_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        state.listeners_proved.store(true, SeqCst);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(state.clone());
        let origin = "https://wake.example.test";
        let main = crate::runtime_capability::tests::window_at(&app, "main", origin);
        state.set_committed_url_for_test(Some(main.url().unwrap()));
        let id = crate::gateway::synthesized_row_id("gw-fb", "alice", &"d".repeat(64));
        state.set_committed_last_remote_origin(Some((origin.into(), id)));
        let (_send, first) = watch::channel(None);
        state.recovery_jobs.lock().unwrap().insert(
            "gw-fb".into(),
            RecoveryJob {
                job_id: 1,
                generation: 0,
                suspend_epoch: 0,
                target_origin: Some(origin.into()),
                cancel: CancellationToken::new(),
                first,
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        // The resume hook has already run. No worker completion or second
        // foreground notification will wake this page.
        assert!(!crate::reload_terminated_main_after_resume(app.handle(), &state).await);
        let (send, mut queued) = tokio::sync::mpsc::unbounded_channel();
        *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
            send.send(job).map_err(|_| "UI closed".to_string())
        }));
        assert!(!crate::on_main_web_content_process_terminated_for_app(
            app.handle(),
            &state
        ));
        let fallback = tokio::time::timeout(Duration::from_secs(2), queued.recv())
            .await
            .expect("the timeout must dispatch even when the worker stalls")
            .unwrap();
        fallback();
        assert!(main.url().unwrap() == mobile_launcher_url(&state).unwrap());
        assert!(!state.has_pending_web_content_termination());
    }

    #[tokio::test]
    async fn launcher_recovery_keeps_another_pages_gateway_worker() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        let (_send, first) = watch::channel(None);
        let cancel = CancellationToken::new();
        state.recovery_jobs.lock().unwrap().insert(
            "gw-other".into(),
            RecoveryJob {
                job_id: 1,
                generation: 0,
                suspend_epoch: 0,
                target_origin: None,
                cancel: cancel.clone(),
                first,
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        app.manage(Arc::clone(&state));

        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        assert!(!cancel.is_cancelled());
        assert!(state.recovery_jobs.lock().unwrap().contains_key("gw-other"));
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn finished_gateway_worker_is_replaced_within_the_same_foreground() {
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(
            serde_json::from_value(serde_json::json!({
                "id":"gw-finished",
                "url":"https://example.test",
                "enabled":true
            }))
            .unwrap(),
        );
        store.lock().unwrap().save(&config).unwrap();
        let old_cancel = CancellationToken::new();
        let (_, first) = watch::channel(None);
        state.recovery_jobs.lock().unwrap().insert(
            "gw-finished".into(),
            RecoveryJob {
                job_id: 1,
                generation: fabric.resume_ticket(),
                suspend_epoch: 0,
                target_origin: None,
                cancel: old_cancel.clone(),
                first,
                finished: Arc::new(AtomicBool::new(true)),
            },
        );
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        start_wireguard_recovery(app.handle(), &state, Some(fabric.resume_ticket())).unwrap();
        assert!(old_cancel.is_cancelled());
        assert!(!state
            .recovery_jobs
            .lock()
            .unwrap()
            .get("gw-finished")
            .unwrap()
            .cancel
            .is_cancelled());
        let (mut first, finished) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-finished").unwrap();
            (job.first.clone(), Arc::clone(&job.finished))
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while first.borrow().is_none() {
                first.changed().await.unwrap();
            }
        })
        .await
        .expect("the replacement worker reaches its first attempt");
        state.cancel_recovery_jobs();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !finished.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the real worker marks its exit after cancellation");
    }

    #[tokio::test]
    async fn failed_recover_now_retries_and_success_cache_ends_on_suspend() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://alice--aaaa.proxy.example/notes",
        );
        state.set_committed_last_remote_origin(Some((
            "https://alice--aaaa.proxy.example".into(),
            "direct-devserver".into(),
        )));
        *state.resume_error.lock().unwrap() = Some("transient".into());
        app.manage(Arc::clone(&state));
        assert!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err()
                .contains("transient")
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Err("transient".into())
        );
        *state.resume_error.lock().unwrap() = None;
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Err("transient".into()),
            "a failed answer remains an error throughout the command limit"
        );
        suspend_mobile(app.handle()).unwrap();
        assert!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err()
                .contains("suspended")
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, None).await,
            ResumeOutcome::Complete
        );
        mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
            .await
            .unwrap();
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 2);
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::too_soon()),
            "only a successful run is a resolved tooSoon answer"
        );
        suspend_mobile(app.handle()).unwrap();
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, None).await,
            ResumeOutcome::Complete
        );
        mobile_recover_connection(app.handle().clone(), window, app.state())
            .await
            .unwrap();
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 3);
    }

    /// A direct devserver's page, opened as the launcher opens it, gets the
    /// local listeners' recovery scope when the person reloads it, rather
    /// than a refusal.
    #[tokio::test]
    async fn a_direct_devserver_page_recovers_the_listeners_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let window =
            crate::runtime_capability::tests::window_at(&app, "main", "https://example.invalid/");
        let conn = crate::devserver::direct_conn("https://box.tail1234.ts.net", "tok").unwrap();
        state.devservers.set("direct-1".into(), conn.clone());
        let page: url::Url = "https://box.tail1234.ts.net/notes/index.html?w=w-1"
            .parse()
            .unwrap();

        crate::wireguard::navigate(
            app.handle(),
            &state,
            "direct-1",
            &conn,
            window.clone(),
            page,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            recovery_scope_for_window(&window, &state),
            Ok((RecoveryScope::ListenersOnly(origin), _)) if origin == "https://box.tail1234.ts.net"
        ));
    }

    #[tokio::test]
    async fn remote_recovery_is_scoped_to_selected_gateway_and_refuses_stale_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let first = "https://alice--aaaa.proxy.example/notes";
        let second = "https://bob--bbbb.proxy.example/notes";
        let window = crate::runtime_capability::tests::window_at(&app, "main", first);
        state.set_committed_last_remote_origin(Some((
            "https://alice--aaaa.proxy.example".into(),
            "gw:aaaa:alice:devserver".into(),
        )));
        assert!(matches!(
            recovery_scope_for_window(&window, &state),
            Ok((RecoveryScope::Gateway { id, origin }, _))
                if id == "gw-aaaa" && origin == "https://alice--aaaa.proxy.example"
        ));

        let (first_tx, first_rx) = watch::channel(None);
        let first_cancel = CancellationToken::new();
        let second_cancel = CancellationToken::new();
        state.recovery_jobs.lock().unwrap().insert(
            "gw-aaaa".into(),
            RecoveryJob {
                job_id: 1,
                generation: 0,
                suspend_epoch: 0,
                target_origin: Some("https://alice--aaaa.proxy.example".into()),
                cancel: first_cancel.clone(),
                first: first_rx.clone(),
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        state.recovery_jobs.lock().unwrap().insert(
            "gw-bbbb".into(),
            RecoveryJob {
                job_id: 2,
                generation: 0,
                suspend_epoch: 0,
                target_origin: Some("https://bob--bbbb.proxy.example".into()),
                cancel: second_cancel.clone(),
                first: first_rx,
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        let _ = first_tx;
        app.manage(Arc::clone(&state));
        mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
            .await
            .unwrap();
        assert!(first_cancel.is_cancelled());
        assert!(!second_cancel.is_cancelled());
        assert!(state.recovery_jobs.lock().unwrap().contains_key("gw-bbbb"));

        window.navigate(second.parse().unwrap()).unwrap();
        assert!(recovery_scope_for_window(&window, &state).is_err());
        assert!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err()
                .contains("currently selected remote origin")
        );
        assert!(!second_cancel.is_cancelled());
        state.set_committed_last_remote_origin(Some((
            "https://bob--bbbb.proxy.example".into(),
            "gw:bbbb:bob:devserver".into(),
        )));
        assert!(matches!(
            recovery_scope_for_window(&window, &state),
            Ok((RecoveryScope::Gateway { id, origin }, _))
                if id == "gw-bbbb" && origin == "https://bob--bbbb.proxy.example"
        ));
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        assert!(second_cancel.is_cancelled());
    }

    #[tokio::test]
    async fn listener_port_collision_switches_to_a_fresh_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let library = chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(library).await;
        let addr = embedded.addr();
        state
            .embedded
            .set(embedded)
            .map_err(|_| "already installed")
            .unwrap();
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = crate::embedded::bind_test_port_with_retry(addr).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        // A failed listener proof must answer before gateway recovery starts.
        *state.resume_error.lock().unwrap() = Some("gateway recovery ran first".into());
        let outcome = complete_mobile_foreground_resume(
            app.handle(),
            foreground_resume_ticket(app.handle()).unwrap(),
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, ResumeOutcome::RecoveryFailed(error) if error == "gateway recovery ran first")
        );
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert!(state.embedded().unwrap().probe_listener().await.unwrap());
        drop(blocker);
        suspend_mobile(app.handle()).unwrap();
        assert!(state.listener_recovery.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn unproved_embedded_origin_stays_parked_during_restart_throttle() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let server = state.embedded().unwrap();
        let original_addr = server.addr();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let home = mobile_launcher_url(&state).unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        server.fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        state.last_listener_restart.lock().unwrap().1 = Some(std::time::Instant::now());
        assert!(restart_listeners(app.handle(), &state)
            .await
            .unwrap_err()
            .contains("already retrying"));
        assert!(server.origin_unproved());
        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(restart_listeners(app.handle(), &state)
            .await
            .unwrap_err()
            .contains("already retrying"));
        assert_eq!(server.addr(), original_addr);
        assert_eq!(main.url().unwrap().scheme(), "data");
        state.last_listener_restart.lock().unwrap().1 = None;
        restart_listeners(app.handle(), &state).await.unwrap();
        assert_ne!(server.addr(), original_addr);
        assert!(!server.origin_unproved());
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
    }

    #[tokio::test]
    async fn healthy_embedded_listener_is_proved_without_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let before = state.embedded().unwrap().listener_task_id();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let mut events_rx = tap_recovery_events(&state);
        let (first, second) = tokio::join!(
            complete_foreground_resume(app.handle(), &state, None),
            complete_foreground_resume(app.handle(), &state, None),
        );
        assert_eq!(first, ResumeOutcome::Complete);
        assert_eq!(second, ResumeOutcome::Complete);
        assert_eq!(state.embedded().unwrap().listener_task_id(), before);
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(*state.last_listener_restart.lock().unwrap(), (None, None));
        let mut previous = 0;
        let mut ready = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            while ready.len() < 2 {
                let event = events_rx.recv().await.unwrap();
                let sequence = event["sequence"].as_u64().unwrap();
                assert!(
                    sequence > previous,
                    "recovery events must be ordered for the page"
                );
                previous = sequence;
                if event["phase"] == "listeners-ready" {
                    ready.push(event);
                }
            }
        })
        .await
        .expect("both listener proofs must report readiness");
        for event in &ready {
            assert_eq!(event["phase"], "listeners-ready");
            assert_eq!(event["replaced"], false);
            assert_eq!(event["affectsCurrentPage"], false);
            assert!(event["gatewayId"].is_null());
        }
    }

    #[tokio::test]
    async fn an_absent_proxy_probe_leaves_the_page_live_after_wake() {
        use std::sync::atomic::Ordering;

        for launcher in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )));
            let state = Arc::new(crate::AppState::with_store(store));
            let fabric = crate::wireguard::tests::fabric().await;
            fabric.probe_unavailable.store(true, Ordering::Release);
            state
                .gateway_manager
                .fabric
                .set(Arc::clone(&fabric))
                .ok()
                .unwrap();
            let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
                chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
            )
            .await;
            state
                .embedded
                .set(embedded)
                .map_err(|_| "installed")
                .unwrap();
            let home = mobile_launcher_url(&state).unwrap();
            let page = if launcher {
                home.clone()
            } else {
                "https://example.test/notes".parse().unwrap()
            };
            let original_bearer = state.embedded().unwrap().launcher_token();
            let app = crate::runtime_capability::tests::mock_mobile_app();
            let main = crate::runtime_capability::tests::window_at(&app, "main", page.as_str());
            app.manage(Arc::clone(&state));

            suspend_mobile(app.handle()).unwrap();
            assert!(!state.listeners_proved.load(Ordering::Acquire));
            let ticket = foreground_resume_ticket(app.handle()).unwrap();
            assert_eq!(
                complete_mobile_foreground_resume(app.handle(), ticket)
                    .await
                    .unwrap(),
                ResumeOutcome::Complete
            );
            assert_eq!(main.url().unwrap(), page);
            assert_eq!(state.embedded().unwrap().launcher_token(), original_bearer);
            assert!(!state.is_computers_error_page());
            assert!(!state.mobile_suspended.load(Ordering::Acquire));
            assert!(state.listeners_proved.load(Ordering::Acquire));
            assert!(!fabric.can_probe_proxy_listener());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_wake_without_a_proxy_probe_is_ready_after_one_refresh() {
        assert_ready_after_one_refresh(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_wake_with_a_proxy_probe_is_ready_after_one_refresh() {
        assert_ready_after_one_refresh(true).await;
    }

    /// A wake refreshes the gateway's tunnel once and reports ready on its
    /// `Ok`, without reading the tunnel's status after it: the stand-in
    /// refresh answers while the silent peer leaves the status unconnected.
    #[cfg(unix)]
    async fn assert_ready_after_one_refresh(probe_available: bool) {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        fabric
            .probe_unavailable
            .store(!probe_available, Ordering::Release);
        assert_eq!(fabric.can_probe_proxy_listener(), probe_available);
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id":"gw-release-seam",
            "url":"https://status.example.test",
            "enabled":true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway);
        store.lock().unwrap().save(&config).unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-release-seam").unwrap();
        fabric.settled().await.unwrap();
        assert!(fabric
            .view("gw-release-seam")
            .1
            .iter()
            .any(|ingress| ingress.status != "connected"));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let home = mobile_launcher_url(&state).unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let mut events_rx = tap_recovery_events(&state);
        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = events_rx.recv().await.unwrap();
                if event["gatewayId"] == "gw-release-seam" && event["phase"] == "ready" {
                    assert_eq!(event["replaced"], false);
                    break;
                }
            }
        })
        .await
        .expect("the refresh's Ok makes the gateway ready");
        assert_eq!(main.url().unwrap(), home);
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(fabric.refresh_calls.load(Ordering::Acquire), 1);
        assert!(fabric
            .view("gw-release-seam")
            .1
            .iter()
            .any(|ingress| ingress.status != "connected"));
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn late_listener_proof_does_not_reprove_a_suspended_launcher() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote: url::Url = "https://example.test/notes".parse().unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", remote.as_str());
        state.set_committed_url_for_test(Some(remote.clone()));
        app.manage(Arc::clone(&state));

        // Queue the proof before suspension, then let it settle afterward.
        let proof_lock = state.listener_recovery_lock.lock().await;
        let proof_started = state.listener_probe_started.notified();
        let app_for_probe = app.handle().clone();
        let state_for_probe = Arc::clone(&state);
        let late =
            tokio::spawn(async move { restart_listeners(&app_for_probe, &state_for_probe).await });
        proof_started.await;
        suspend_mobile(app.handle()).unwrap();
        drop(proof_lock);
        let _ = tokio::time::timeout(Duration::from_secs(2), late)
            .await
            .expect("the late proof settles")
            .unwrap();
        assert!(state.mobile_suspended.load(Ordering::Acquire));
        assert!(!state.listeners_proved.load(Ordering::Acquire));

        let server = state.embedded().unwrap();
        let addr = server.addr();
        server.stop_listener_for_test().await;
        let holder = crate::embedded::bind_test_port_with_retry(addr).unwrap();
        crate::back_to_computers(app.handle());
        assert_eq!(main.url().unwrap().scheme(), "data");
        drop(holder);
    }

    #[tokio::test]
    async fn every_unsafe_embedded_probe_error_rotates_and_rebinds() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;

        for kind in [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionAborted,
            ErrorKind::NotConnected,
            ErrorKind::UnexpectedEof,
            ErrorKind::Other,
            ErrorKind::TimedOut,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionRefused,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )));
            let state = Arc::new(crate::AppState::with_store(store));
            let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
                chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
            )
            .await;
            state
                .embedded
                .set(embedded)
                .map_err(|_| "installed")
                .unwrap();
            let server = state.embedded().unwrap();
            let bearer = server.launcher_token();
            server.fail_next_probe_for_test(kind);
            let app = crate::runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));
            restart_listeners(app.handle(), &state).await.unwrap();
            assert_ne!(server.launcher_token(), bearer, "{kind:?}");
            assert!(
                state.last_listener_restart.lock().unwrap().1.is_some(),
                "{kind:?}"
            );
            assert!(state.listeners_proved.load(Ordering::Acquire), "{kind:?}");
            assert!(server.probe_listener().await.unwrap(), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn embedded_would_block_is_unknown_without_a_rebind() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let bearer = server.launcher_token();
        server.fail_next_probe_for_test(ErrorKind::WouldBlock);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        assert!(restart_listeners(app.handle(), &state).await.is_err());
        assert_ne!(server.launcher_token(), bearer);
        assert!(state.last_listener_restart.lock().unwrap().1.is_none());
        assert!(!state.listeners_proved.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn foreign_embedded_port_that_accepts_and_closes_moves_to_fresh_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let old_bearer = server.launcher_token();
        let home = mobile_launcher_url(&state).unwrap();
        let addr = server.addr();
        server.stop_listener_for_test().await;
        let fake = tokio::net::TcpListener::from_std(
            crate::embedded::bind_test_port_with_retry(addr).unwrap(),
        )
        .unwrap();
        let holder = tokio::spawn(async move {
            while let Ok((socket, _)) = fake.accept().await {
                drop(socket);
            }
        });
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let outcome = complete_foreground_resume(app.handle(), &state, None).await;
        assert_eq!(outcome, ResumeOutcome::Complete);
        assert_ne!(server.addr(), addr);
        assert_ne!(main.url().unwrap(), home);
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
        state.cancel_listener_recovery();
        assert_ne!(server.launcher_token(), old_bearer);
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        holder.abort();
        let _ = holder.await;
    }

    /// A direct devserver has no tunnel: recovering its page proves the
    /// listeners and starts no gateway recovery, so nothing is refreshed,
    /// while the launcher's recovery refreshes the same gateway once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_direct_devservers_page_recovers_without_a_tunnel_refresh() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id":"gw-beside-direct",
            "url":"https://beside.example.test",
            "enabled":true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway);
        store.lock().unwrap().save(&config).unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-beside-direct").unwrap();
        fabric.settled().await.unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let direct = "https://devbox.example.test";
        let main =
            crate::runtime_capability::tests::window_at(&app, "main", &format!("{direct}/notes"));
        state.set_committed_last_remote_origin(Some((direct.into(), "direct-1".into())));
        app.manage(Arc::clone(&state));

        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            mobile_recover_connection(app.handle().clone(), main.clone(), app.state()),
        )
        .await
        .expect("a direct page's recovery answers");
        assert!(answer.is_ok(), "{answer:?}");
        assert!(state.recovery_jobs.lock().unwrap().is_empty());
        assert_eq!(fabric.refresh_attempts.load(Ordering::Acquire), 0);
        assert_eq!(fabric.refresh_calls.load(Ordering::Acquire), 0);

        main.navigate(mobile_launcher_url(&state).unwrap()).unwrap();
        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            mobile_recover_connection(app.handle().clone(), main.clone(), app.state()),
        )
        .await
        .expect("the launcher's recovery answers");
        assert!(answer.is_ok(), "{answer:?}");
        tokio::time::timeout(Duration::from_secs(5), async {
            while fabric.refresh_calls.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the launcher's recovery refreshes the gateway");
        assert_eq!(fabric.refresh_calls.load(Ordering::Acquire), 1);
        state.cancel_recovery_jobs();
    }

    /// A gateway recovery whose first attempt timed out on a held refresh,
    /// now in a 30 s backoff.
    #[cfg(unix)]
    struct HeldRecovery {
        _dir: tempfile::TempDir,
        _app: tauri::App<tauri::test::MockRuntime>,
        state: Arc<crate::AppState>,
        fabric: Arc<crate::wireguard::Fabric>,
        gate: Arc<tokio::sync::Semaphore>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(unix)]
    impl HeldRecovery {
        fn calls(&self) -> u64 {
            self.fabric
                .refresh_calls
                .load(std::sync::atomic::Ordering::Acquire)
        }

        fn attempts(&self) -> u64 {
            self.fabric
                .refresh_attempts
                .load(std::sync::atomic::Ordering::Acquire)
        }

        fn finished(&self) -> bool {
            self.finished.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[cfg(unix)]
    async fn held_recovery() -> HeldRecovery {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *fabric.refresh_gate.lock().unwrap() = Arc::clone(&gate);
        *fabric.first_recovery_backoff.lock().unwrap() = Some(Duration::from_secs(30));
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id":"gw-join",
            "url":"https://join.example.test",
            "enabled":true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway);
        store.lock().unwrap().save(&config).unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-join").unwrap();
        fabric.settled().await.unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        start_wireguard_recovery(app.handle(), &state, Some(fabric.resume_ticket())).unwrap();
        let (mut first, finished) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-join").expect("a recovery job for the gateway");
            (job.first.clone(), Arc::clone(&job.finished))
        };
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(answer) = first.borrow_and_update().clone() {
                    break answer;
                }
                first.changed().await.unwrap();
            }
        })
        .await
        .expect("the first attempt answers after its wait");
        assert!(first.unwrap_err().contains("timed out"));
        let held = HeldRecovery {
            _dir: dir,
            _app: app,
            state,
            fabric,
            gate,
            finished,
        };
        assert_eq!(held.calls(), 1);
        assert!(!held.finished());
        held
    }

    /// An attempt that times out on a refresh leaves it running; when it
    /// answers during the backoff, the next attempt joins the answer at once
    /// and the gateway is ready after one tunnel refresh.
    #[cfg(unix)]
    #[tokio::test]
    async fn recovery_joins_its_refresh_and_is_ready_when_it_answers() {
        let held = held_recovery().await;
        held.gate.close();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !held.finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the gateway is ready once its refresh answers, not after the backoff");
        assert_eq!(held.calls(), 1);
        assert_eq!(held.attempts(), 2);
        held.state.cancel_recovery_jobs();
    }

    /// An answer ends the backoff only after a wait that timed out: an
    /// attempt that fails before its refresh keeps the whole backoff, though
    /// the answer is still kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recovery_failing_before_its_refresh_keeps_its_backoff() {
        let held = held_recovery().await;
        held.fabric
            .fail_refresh
            .store(true, std::sync::atomic::Ordering::Release);
        held.gate.close();
        tokio::time::timeout(Duration::from_secs(5), async {
            while held.attempts() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the answer ends the first backoff");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(held.attempts(), 2, "a failed attempt skipped its backoff");
        assert!(!held.finished());
        held.state.cancel_recovery_jobs();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scoped_recovery_waits_for_its_gateway_failure() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        fabric
            .fail_refresh
            .store(true, std::sync::atomic::Ordering::Release);
        state
            .gateway_manager
            .fabric
            .set(fabric.clone())
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-wait",
            "url": "https://wait.example.test",
            "enabled": true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        {
            let mut guard = store.lock().unwrap();
            let mut config = guard.get().unwrap();
            config.gateways.push(gateway);
            guard.save(&config).unwrap();
        }
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://wait.p1.localtest.me/page";
        let window = crate::runtime_capability::tests::window_at(&app, "main", remote);
        state.set_committed_last_remote_origin(Some((
            "https://wait.p1.localtest.me".into(),
            "gw:wait:owner:devserver".into(),
        )));
        app.manage(Arc::clone(&state));

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            mobile_recover_connection(app.handle().clone(), window, app.state()),
        )
        .await
        .expect("scoped recovery must answer within the first-attempt bound");
        assert!(result.unwrap_err().contains("test refresh failed"));
        assert!(
            fabric
                .refresh_attempts
                .load(std::sync::atomic::Ordering::Acquire)
                > 0
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn gateway_ready_signals_launcher_library_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-ready",
            "url": "https://ready.example.test",
            "enabled": true,
        }))
        .unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut config = guard.get().unwrap();
            config.gateways.push(gateway);
            guard.save(&config).unwrap();
        }
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(fabric.clone())
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        let changed = embedded.library_change_notify();
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let waiter = tokio::spawn(async move { changed.notified().await });
        tokio::task::yield_now().await;
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let mut attempts =
            start_wireguard_recovery(app.handle(), &state, Some(fabric.resume_ticket())).unwrap();
        let mut first = attempts.pop().expect("enabled gateway has a worker");
        tokio::time::timeout(Duration::from_secs(2), async {
            while first.borrow().is_none() {
                first.changed().await.unwrap();
            }
        })
        .await
        .expect("gateway first attempt answers");
        assert_eq!(first.borrow().clone(), Some(Ok(())));
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("gateway ready re-lists the launcher")
            .unwrap();
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn embedded_timeout_with_live_accept_task_rotates_and_rebinds() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let original_bearer = server.launcher_token();
        let original_url = mobile_launcher_url(&state).unwrap();
        assert!(server.listener_task_alive());
        server.fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", original_url.as_str());
        app.manage(Arc::clone(&state));

        restart_listeners(app.handle(), &state).await.unwrap();

        assert!(server.listener_task_alive());
        assert!(server.probe_listener().await.unwrap());
        assert_ne!(server.launcher_token(), original_bearer);
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
    }

    #[tokio::test]
    async fn embedded_only_timeout_keeps_remote_page_selected() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let original_bearer = server.launcher_token();
        server.fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://proxy.example.test/page?lib=lib-example";
        let main = crate::runtime_capability::tests::window_at(&app, "main", remote);
        app.manage(Arc::clone(&state));

        restart_listeners(app.handle(), &state).await.unwrap();

        assert_eq!(main.url().unwrap().as_str(), remote);
        assert_ne!(server.launcher_token(), original_bearer);
        assert!(!state.is_computers_error_page());
        assert!(server.probe_listener().await.unwrap());
    }

    #[tokio::test]
    async fn foreign_embedded_port_parks_page_rotates_bearer_and_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let old = state.embedded().unwrap().launcher_token();
        let home = mobile_launcher_url(&state).unwrap();
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let fake = tokio::net::TcpListener::from_std(
            crate::embedded::bind_test_port_with_retry(addr).unwrap(),
        )
        .unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let received = Arc::clone(&seen);
        let impostor = tokio::spawn(async move {
            while let Ok((mut socket, _)) = fake.accept().await {
                let mut buf = [0u8; 2048];
                let read = socket.read(&mut buf).await.unwrap();
                received
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..read]).into_owned());
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                socket.write_all(&[0u8; 32]).await.unwrap();
            }
        });
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, None).await,
            ResumeOutcome::Complete
        );
        assert_ne!(state.embedded().unwrap().launcher_token(), old);
        assert_ne!(state.embedded().unwrap().addr(), addr);
        for request in seen.lock().unwrap().iter() {
            assert!(!request.contains("Authorization:"));
            assert!(!request.contains("Cookie:"));
            assert!(!request.contains(&old));
        }
        let new_home = mobile_launcher_url(&state).unwrap();
        assert_eq!(main.url().unwrap(), new_home);
        assert_ne!(new_home, home);
        assert_eq!(
            crate::runtime_capability::mint_launcher_origin_grant(
                app.handle(),
                state.embedded().unwrap().addr()
            ),
            Ok(false),
            "the fresh port's origin was not granted the launcher's commands"
        );
        assert!(state.embedded().unwrap().probe_listener().await.unwrap());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .get(format!(
                "http://{}/api/library/devservers",
                state.embedded().unwrap().addr()
            ))
            .bearer_auth(&old)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        impostor.abort();
        let _ = impostor.await;
    }

    #[tokio::test]
    async fn silent_foreign_port_is_replaced_after_a_bounded_probe() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let old = state.embedded().unwrap().launcher_token();
        let home = mobile_launcher_url(&state).unwrap();
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let fake = tokio::net::TcpListener::from_std(
            crate::embedded::bind_test_port_with_retry(addr).unwrap(),
        )
        .unwrap();
        let holder = tokio::spawn(async move {
            let (_socket, _) = fake.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let outcome = complete_foreground_resume(app.handle(), &state, None).await;
        assert_eq!(outcome, ResumeOutcome::Complete);
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert_ne!(state.embedded().unwrap().launcher_token(), old);
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        assert!(state.embedded().unwrap().listener_task_alive());
        assert!(state.embedded().unwrap().probe_listener().await.unwrap());
        holder.abort();
    }

    #[tokio::test]
    async fn page_recovery_cannot_resume_a_suspended_app() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://alice--aaaa.proxy.example/notes",
        );
        state.set_committed_last_remote_origin(Some((
            "https://alice--aaaa.proxy.example".into(),
            "gw:aaaa:alice:devserver".into(),
        )));
        app.manage(Arc::clone(&state));
        suspend_mobile(app.handle()).unwrap();
        assert!(
            mobile_recover_connection(app.handle().clone(), window, app.state())
                .await
                .unwrap_err()
                .contains("suspended")
        );
        assert_eq!(fabric.resume_ticket() & 1, 1);
        assert!(crate::gateway::is_roster_poll_suspended(&state));
        assert!(state.recovery_now.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn suspend_does_not_cancel_a_worker_registered_after_its_cancel_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let fresh = CancellationToken::new();
        let fresh_for_hook = fresh.clone();
        let state_for_hook = Arc::clone(&state);
        *fabric.on_suspend.lock().unwrap() = Some(Arc::new(move || {
            let (_, first) = watch::channel(None);
            state_for_hook.recovery_jobs.lock().unwrap().insert(
                "new-foreground".into(),
                RecoveryJob {
                    job_id: 1,
                    generation: 2,
                    suspend_epoch: state_for_hook
                        .suspend_epoch
                        .load(std::sync::atomic::Ordering::Acquire),
                    target_origin: None,
                    cancel: fresh_for_hook.clone(),
                    first,
                    finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
            );
        }));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        suspend_mobile(app.handle()).unwrap();
        assert!(
            !fresh.is_cancelled(),
            "suspend may cancel only workers it owned before advancing the epoch"
        );
        assert!(state
            .recovery_jobs
            .lock()
            .unwrap()
            .contains_key("new-foreground"));
        *fabric.on_suspend.lock().unwrap() = None;
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn foreground_resume_reports_complete_and_superseded_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let no_fabric = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), no_fabric).await,
            Ok(ResumeOutcome::Complete)
        );

        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .map_err(|_| "already installed")
            .unwrap();
        let stale = foreground_resume_ticket(app.handle()).unwrap();
        fabric.suspend();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), stale).await,
            Ok(ResumeOutcome::Superseded)
        );

        *state.resume_error.lock().unwrap() = Some("fake recovery failed".into());
        let retry = foreground_resume_ticket(app.handle()).unwrap();
        assert!(matches!(
            complete_mobile_foreground_resume(app.handle(), retry).await,
            Ok(ResumeOutcome::RecoveryFailed(_))
        ));
    }

    #[test]
    fn callback_query_pins_the_exact_callback_shape() {
        assert_eq!(
            mobile_callback_query("chan://auth/callback?code=c1&state=s1").as_deref(),
            Ok("code=c1&state=s1"),
        );
        assert_eq!(
            mobile_callback_query("chan://auth/callback").as_deref(),
            Ok(""),
            "a missing query classifies downstream, never here",
        );
        assert_eq!(
            mobile_callback_query("chan://auth/callback?code=c1#frag").as_deref(),
            Ok("code=c1"),
            "a fragment is ignored; only the query classifies",
        );
        for url in [
            "https://auth/callback?code=c1",
            "chan://evil.example/callback?code=c1",
            "chan://auth@evil.example/callback?code=c1",
            "chan://auth:1/callback?code=c1",
            "chan://auth/callback/x?code=c1",
            "chan://auth/other?code=c1",
            "chan://auth?code=c1",
            "::::",
            "",
        ] {
            assert!(
                mobile_callback_query(url).is_err(),
                "{url:?} is not the mobile callback",
            );
        }
    }

    #[test]
    fn redirect_uri_is_the_registered_callback() {
        assert_eq!(MOBILE_REDIRECT_URI, "chan://auth/callback");
        assert_eq!(MOBILE_CALLBACK_SCHEME, "chan");
        assert!(
            mobile_callback_query(MOBILE_REDIRECT_URI).is_ok(),
            "the redirect we send parses as the callback we accept",
        );
    }

    fn direct_conn() -> crate::devserver::DevserverConn {
        crate::devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: 7000,
            token: "token".into(),
            name: "direct".into(),
            gateway: None,
        }
    }

    fn gateway_conn() -> crate::devserver::DevserverConn {
        let mut conn = direct_conn();
        conn.gateway = Some(Box::new(crate::devserver::GatewayConn::new(
            "https://id.example".into(),
            "https://id.example/mobile/v1/devserver/entry".into(),
            "https://owner--disc.proxy.example".into(),
            "chan_pat_x".into(),
        )));
        conn
    }

    #[test]
    fn mobile_open_takes_connected_gateway_and_direct_rows() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::AppState::with_store(Arc::new(std::sync::Mutex::new(
            crate::config::ConfigStore::at_path(dir.path().join("config.json")),
        )));
        assert_eq!(
            mobile_devserver_conn(&state, "gw:1").err().unwrap(),
            "devserver is not connected",
        );
        state.devservers.set("direct".into(), direct_conn());
        let (conn, _) = mobile_devserver_conn(&state, "direct").expect("a direct row opens");
        assert!(conn.gateway.is_none());
        state.devservers.set("gw:1".into(), gateway_conn());
        let (conn, _) = mobile_devserver_conn(&state, "gw:1").expect("gateway-backed row opens");
        assert!(conn.gateway.is_some());
    }

    #[test]
    fn launcher_url_format() {
        let addr: std::net::SocketAddr = "127.0.0.1:8471".parse().unwrap();
        assert_eq!(
            launcher_url_for_addr(addr, "tok-123").unwrap().as_str(),
            "http://127.0.0.1:8471/?t=tok-123"
        );
        assert_eq!(
            launcher_url_for_addr(addr, "a+b&c=d/e").unwrap().as_str(),
            "http://127.0.0.1:8471/?t=a%2Bb%26c%3Dd%2Fe",
            "bearer token query parameter must be URL-encoded"
        );
    }

    #[test]
    fn launcher_url_needs_the_embedded_library() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        assert_eq!(
            mobile_launcher_url(&state).unwrap_err(),
            "the local library is not running",
        );
    }

    #[tokio::test]
    async fn mobile_open_refuses_before_app_setup_stashes_handle() {
        // Mobile boot setup stashes MOBILE_APP on device; in a host unit
        // test MOBILE_APP is unset, so the open refuses before touching the
        // connection.
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        assert!(mobile_app_handle().is_none());
        let refused = mobile_open_devserver(
            &state,
            "gw:1",
            chan_server::WindowKind::Workspace,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            refused.contains("not ready"),
            "an unstashed open names the missing handle: {refused}",
        );

        let record = chan_server::WindowRecord {
            window_id: "w-1".into(),
            library_id: "lib-1".into(),
            kind: chan_server::WindowKind::Workspace,
            title: "notes Window 1".into(),
            ordinal: 1,
            label: "notes".into(),
            workspace_path: Some("/srv/notes".into()),
            prefix: "/notes".into(),
            token: "tok".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let refused_existing = mobile_open_existing_window(&state, "gw:1", &record)
            .await
            .unwrap_err();
        assert!(refused_existing.contains("not ready"), "{refused_existing}");
    }

    #[tokio::test]
    async fn mobile_open_existing_window_navigates_main_to_gateway_tenant_url() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let conn = gateway_conn();
        conn.gateway
            .as_ref()
            .unwrap()
            .seed_fresh_session_for_test("csrf-open");
        let record = chan_server::WindowRecord {
            window_id: "w-42".into(),
            library_id: "lib-99".into(),
            kind: chan_server::WindowKind::Workspace,
            title: "notes Window 1".into(),
            ordinal: 1,
            label: "notes".into(),
            workspace_path: Some("/srv/notes".into()),
            prefix: "/api/notes-1a2b3c".into(),
            token: "unused-on-gateway".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };

        let app = tauri::test::mock_app();
        // Refuses when disconnected.
        assert_eq!(
            mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
                .await
                .unwrap_err(),
            "devserver is not connected"
        );

        state.devservers.set("gw:1".into(), conn);
        // Refuses when main webview does not exist.
        assert!(
            mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
                .await
                .unwrap_err()
                .contains("no main webview")
        );

        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .expect("mock main webview");

        mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
            .await
            .expect("existing gateway window opens in main");
        let navigated = main.url().unwrap();
        assert_eq!(
            format!(
                "{}{}",
                navigated.origin().ascii_serialization(),
                navigated.path()
            ),
            "https://owner--disc.proxy.example/api/notes-1a2b3c/index.html"
        );
        let pairs: std::collections::HashMap<String, String> =
            navigated.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("w").map(String::as_str), Some("w-42"));
        assert_eq!(pairs.get("lib").map(String::as_str), Some("lib-99"));
        assert_eq!(pairs.get("kind"), None);
        assert_eq!(pairs.get("seed"), None);
        assert_eq!(pairs.get("start"), None);
        assert_eq!(
            pairs.get("h").map(String::as_str),
            crate::serve::desktop_holder_tag()
        );
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((
                "https://owner--disc.proxy.example".to_string(),
                "gw:1".to_string()
            ))
        );
    }

    /// Settle a mobile query against a live slot through the real
    /// [`crate::auth::settle_mobile_query`], holding the slot lock the
    /// desktop callback tests serialize on.
    async fn settle_against_test_slot(query: &str) -> bool {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::settle_mobile_query(app.handle().clone(), "gw-mobile", &attempt, query);
        // The spawned settle runs detached; the slot verdict is synchronous.
        !crate::auth::tests::take_pending_for_test()
    }

    #[tokio::test]
    async fn mobile_query_consumes_the_slot_on_a_state_match() {
        // The error arm, so no redeem runs: classify plus take plus the
        // spawned settle are what this proves, and the redeem is the shared
        // desktop path with its own tests.
        assert!(
            settle_against_test_slot("error=user_cancelled&state=cancel-test").await,
            "a matching mobile query consumes the slot",
        );
    }

    #[tokio::test]
    async fn mobile_query_ignores_a_mismatch_and_leaves_the_slot() {
        assert!(
            !settle_against_test_slot("error=user_cancelled&state=wrong").await,
            "a state mismatch ignores without consuming",
        );
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::settle_mobile_query(app.handle().clone(), "gw-other", &attempt, "code=c1");
        assert!(
            crate::auth::tests::take_pending_for_test(),
            "another id ignores without consuming",
        );
    }

    #[tokio::test]
    async fn mobile_fail_consumes_only_its_own_slot() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::fail_mobile_signin(
            app.handle().clone(),
            "gw-other",
            &attempt,
            "sheet gone".into(),
        );
        assert!(
            crate::auth::tests::take_pending_for_test(),
            "a foreign fail leaves the slot",
        );
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        crate::auth::fail_mobile_signin(
            app.handle().clone(),
            "gw-mobile",
            &attempt,
            "sheet gone".into(),
        );
        assert!(
            !crate::auth::tests::take_pending_for_test(),
            "a matching fail consumes the slot",
        );
    }

    #[test]
    fn malformed_callback_maps_to_a_fail_carrying_the_reason() {
        match mobile_callback_action("chan://auth/callback?code=c1&state=s1") {
            MobileCallbackAction::Settle(query) => {
                assert_eq!(query, "code=c1&state=s1");
            }
            MobileCallbackAction::Fail(message) => {
                panic!("a well-formed callback settles, failing with: {message}")
            }
        }
        match mobile_callback_action("chan://auth/other?code=c1") {
            MobileCallbackAction::Fail(message) => {
                assert!(
                    message.contains("another path"),
                    "the fail carries the system's words: {message}"
                );
            }
            MobileCallbackAction::Settle(query) => {
                panic!("a malformed callback fails, settling with: {query}")
            }
        }
    }

    #[tokio::test]
    async fn malformed_callback_fails_loudly_instead_of_ignoring() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        settle_mobile_outcome(
            app.handle().clone(),
            "gw-mobile",
            &attempt,
            MobileAuthOutcome::CallbackUrl("https://evil.example/phish?code=c1".into()),
        );
        assert!(
            !crate::auth::tests::take_pending_for_test(),
            "a malformed callback fails the slot instead of ignoring it",
        );
    }

    #[tokio::test]
    async fn cancel_and_failure_outcomes_consume_the_slot() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        for outcome in [
            MobileAuthOutcome::Cancelled,
            MobileAuthOutcome::Failed("sheet exploded".into()),
        ] {
            let attempt = Arc::new(GatewayAttempt::default());
            crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
            settle_mobile_outcome(app.handle().clone(), "gw-mobile", &attempt, outcome);
            assert!(
                !crate::auth::tests::take_pending_for_test(),
                "a terminal outcome fails the slot instead of ignoring it",
            );
        }
    }

    #[tokio::test]
    async fn mobile_query_with_no_slot_ignores_quietly() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        assert!(
            !crate::auth::tests::take_pending_for_test(),
            "the serial lock means no slot is live here",
        );
        let attempt = Arc::new(GatewayAttempt::default());
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::settle_mobile_query(app.handle().clone(), "gw-mobile", &attempt, "code=c1");
    }

    fn test_window_record(
        window_id: &str,
        library_id: &str,
        kind: chan_server::WindowKind,
    ) -> chan_server::WindowRecord {
        chan_server::WindowRecord {
            window_id: window_id.into(),
            library_id: library_id.into(),
            kind,
            title: "Test".into(),
            ordinal: 1,
            label: "Test".into(),
            workspace_path: Some("/srv/notes".into()),
            prefix: "/notes".into(),
            token: "tok".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        }
    }

    fn query_map(url: &url::Url) -> std::collections::HashMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    #[test]
    fn mobile_window_target_url_stamps_every_branch_and_sanitizes_client_name() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.client_session_name = "iPhone 16 & Pro".into();
            store.save(&cfg).unwrap();
        }
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-99".into());
        state
            .devserver_feed
            .set_color("gw:1".into(), Some("#112233".into()));

        // Workspace with start_terminal, untrusted client_name, and feed pane fallback.
        let mut ws = test_window_record("w-1/a", "lib-99", chan_server::WindowKind::Workspace);
        ws.start_terminal = true;
        let ws_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/notes/index.html?client_name=evil",
            &ws,
            Some("deadbeef00112233"),
        )
        .unwrap();
        let ws_q = query_map(&ws_url);
        assert_eq!(
            ws_q.get("client_name").map(String::as_str),
            Some("iPhone 16 & Pro")
        );
        assert_eq!(ws_q.get("w").map(String::as_str), Some("w-1/a"));
        assert_eq!(ws_q.get("h").map(String::as_str), Some("deadbeef00112233"));
        assert_eq!(ws_q.get("start").map(String::as_str), Some("terminal"));
        assert_eq!(ws_q.get("lib").map(String::as_str), Some("lib-99"));
        assert_eq!(ws_q.get("pane").map(String::as_str), Some("#112233"));
        assert_eq!(ws_q.get("kind"), None);
        assert_eq!(ws_q.get("seed"), None);
        assert!(ws_url.as_str().contains("pane=%23112233"), "{ws_url}");
        assert!(ws_url.as_str().contains("w=w-1%2Fa"), "{ws_url}");
        assert!(!ws_url.as_str().contains("evil"), "{ws_url}");

        // Standalone tmux terminal stamps kind=terminal and seed=0.
        let mut term = test_window_record("w-2", "lib-99", chan_server::WindowKind::Terminal);
        term.tmux = Some(chan_server::TmuxWindowMark {
            connection: "tmux-1".into(),
            control: false,
            user_label: false,
        });
        let term_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/terminal/index.html",
            &term,
            Some("holder1"),
        )
        .unwrap();
        let term_q = query_map(&term_url);
        assert_eq!(term_q.get("kind").map(String::as_str), Some("terminal"));
        assert_eq!(term_q.get("seed").map(String::as_str), Some("0"));
        assert_eq!(term_q.get("start"), None);

        // Plain terminal without tmux omits seed.
        term.tmux = None;
        let plain_term_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/terminal/index.html",
            &term,
            Some("holder1"),
        )
        .unwrap();
        assert_eq!(query_map(&plain_term_url).get("seed"), None);

        // Control terminal stamps kind=control and preserves raw ?t= alongside stripped client_name.
        term.control = true;
        term.tmux = Some(chan_server::TmuxWindowMark {
            connection: "tmux-1".into(),
            control: true,
            user_label: false,
        });
        let ctrl_url = mobile_window_target_url(
            &state,
            "http://127.0.0.1:7001/control-0/index.html?client_name=evil&t=raw-tok",
            &term,
            None,
        )
        .unwrap();
        let ctrl_q = query_map(&ctrl_url);
        assert_eq!(ctrl_q.get("t").map(String::as_str), Some("raw-tok"));
        assert_eq!(ctrl_q.get("kind").map(String::as_str), Some("control"));
        assert_eq!(ctrl_q.get("seed").map(String::as_str), Some("0"));
        assert_eq!(ctrl_q.get("client_name"), None);
        assert_eq!(ctrl_q.get("h"), None);

        // Empty client_session_name omits client_name even when holder is Some.
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.client_session_name.clear();
            store.save(&cfg).unwrap();
        }
        let empty_name_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/notes/index.html?client_name=evil",
            &ws,
            Some("holder1"),
        )
        .unwrap();
        assert_eq!(query_map(&empty_name_url).get("client_name"), None);
    }

    #[tokio::test]
    async fn mobile_open_existing_window_unhides_refreshes_feed_and_stamps_url() {
        use chan_server::DevserverFeedSource;

        let hidden_flag = Arc::new(std::sync::Mutex::new(true));
        let vis_requests = Arc::new(std::sync::Mutex::new(Vec::<(
            String,
            serde_json::Value,
            Option<String>,
            Option<String>,
        )>::new()));
        let hidden_r = Arc::clone(&hidden_flag);
        let vis_r = Arc::clone(&vis_requests);
        let hidden_list = Arc::clone(&hidden_flag);

        let router = axum::Router::new()
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post(
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          headers: axum::http::HeaderMap,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let hidden = Arc::clone(&hidden_r);
                        let vis = Arc::clone(&vis_r);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            let csrf = headers
                                .get("x-chan-csrf")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            vis.lock().unwrap().push((id, body.clone(), cookie, csrf));
                            if let Some(val) = body.get("hidden").and_then(|v| v.as_bool()) {
                                *hidden.lock().unwrap() = val;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let hidden = *hidden_list.lock().unwrap();
                    async move {
                        let mut rec = test_window_record(
                            "w-77",
                            "lib-77",
                            chan_server::WindowKind::Workspace,
                        );
                        rec.prefix = "/api/notes".into();
                        rec.hidden = hidden;
                        axum::Json(vec![rec])
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-unhide");
        state.devservers.set(
            "gw:1".into(),
            crate::devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        let mut record = test_window_record("w-77", "lib-77", chan_server::WindowKind::Workspace);
        record.prefix = "/api/notes".into();
        record.hidden = true;
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(std::sync::Mutex::new(
                crate::state::DevserverWindowSnapshot::from(vec![record.clone()]),
            )),
        );
        state
            .devserver_feed
            .set_color("gw:1".into(), Some("#abcdef".into()));

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
            .await
            .expect("open existing hidden window");

        let vis = vis_requests.lock().unwrap().clone();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].0, "w-77");
        assert_eq!(vis[0].1, serde_json::json!({ "hidden": false }));
        assert!(vis[0]
            .2
            .as_deref()
            .is_some_and(|c| c.contains("__Host-devserver_gate=test-gate")));
        assert_eq!(vis[0].3.as_deref(), Some("csrf-unhide"));

        let feed_windows = state.devserver_feed.windows();
        assert_eq!(feed_windows.len(), 1);
        assert!(!feed_windows[0].hidden);

        let q = query_map(&main.url().unwrap());
        assert_eq!(q.get("w").map(String::as_str), Some("w-77"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-77"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#abcdef"));

        server.abort();
    }

    /// An Open of a new window that a disconnect, a same-row replacement or
    /// a policy change overtakes while the devserver mints the window fails
    /// without moving `"main"` or its recorded page; with nothing in its way
    /// it lands.
    #[tokio::test]
    async fn an_overtaken_open_leaves_main_and_its_recorded_page_alone() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let hold = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router = {
            let (hold, entered, release) = (
                Arc::clone(&hold),
                Arc::clone(&entered),
                Arc::clone(&release),
            );
            axum::Router::new().route(
                "/api/library/windows",
                axum::routing::post(
                    move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let (hold, entered, release) = (
                            Arc::clone(&hold),
                            Arc::clone(&entered),
                            Arc::clone(&release),
                        );
                        async move {
                            if hold.load(Ordering::Acquire) {
                                entered.notify_one();
                                release.notified().await;
                            }
                            axum::Json(test_window_record("w-open", "lib-open", req.kind))
                        }
                    },
                )
                .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::AppState::with_store(Arc::new(
            std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )),
        )));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let start: url::Url = "about:blank".parse().unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", start.as_str());
        state.set_committed_url_for_test(Some(start.clone()));
        let conn = || crate::devserver::direct_conn(&origin, "tok").unwrap();
        let open = || {
            mobile_open_devserver_with_app(
                app.handle(),
                &state,
                "row",
                chan_server::WindowKind::Workspace,
                None,
                false,
            )
        };

        state.devservers.set("row".into(), conn());
        let (result, ()) = tokio::join!(open(), async {
            entered.notified().await;
            crate::disconnect_devserver(app.handle(), &state, "row").await;
            release.notify_one();
        });
        assert!(result.is_err(), "an Open a disconnect overtook landed");
        assert_eq!(main.url().unwrap(), start);
        assert_eq!(state.committed_url(), Some(start.clone()));
        assert!(state.last_remote_origin_snapshot().is_none());

        state.devservers.set("row".into(), conn());
        let (result, ()) = tokio::join!(open(), async {
            entered.notified().await;
            state.devservers.set("row".into(), conn());
            release.notify_one();
        });
        assert!(result.is_err(), "an Open a replacement overtook landed");
        assert_eq!(main.url().unwrap(), start);
        assert_eq!(state.committed_url(), Some(start.clone()));
        assert!(state.last_remote_origin_snapshot().is_none());

        let (result, ()) = tokio::join!(open(), async {
            entered.notified().await;
            state.bump_native_policy_generation("row");
            release.notify_one();
        });
        assert!(result.is_err(), "an Open a policy change overtook landed");
        assert_eq!(main.url().unwrap(), start);
        assert_eq!(state.committed_url(), Some(start.clone()));
        assert!(state.last_remote_origin_snapshot().is_none());

        hold.store(false, Ordering::Release);
        open().await.expect("an Open with nothing in its way lands");
        let shown = main.url().unwrap();
        assert_eq!(shown.origin().ascii_serialization(), origin);
        assert_eq!(state.committed_url(), Some(shown));
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((origin.clone(), "row".to_string()))
        );
        server.abort();
    }

    /// The same for an Open of an existing hidden window, overtaken while
    /// the devserver unhides it.
    #[tokio::test]
    async fn an_overtaken_open_of_an_existing_window_leaves_main_and_its_recorded_page_alone() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let hold = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router = {
            let (hold, entered, release) = (
                Arc::clone(&hold),
                Arc::clone(&entered),
                Arc::clone(&release),
            );
            axum::Router::new()
                .route(
                    "/api/library/windows/w-open/visibility",
                    axum::routing::post(move || {
                        let (hold, entered, release) = (
                            Arc::clone(&hold),
                            Arc::clone(&entered),
                            Arc::clone(&release),
                        );
                        async move {
                            if hold.load(Ordering::Acquire) {
                                entered.notify_one();
                                release.notified().await;
                            }
                        }
                    }),
                )
                .route(
                    "/api/library/windows",
                    axum::routing::get(|| async {
                        axum::Json(Vec::<chan_server::WindowRecord>::new())
                    }),
                )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::AppState::with_store(Arc::new(
            std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )),
        )));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let start: url::Url = "about:blank".parse().unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", start.as_str());
        state.set_committed_url_for_test(Some(start.clone()));
        let mut record =
            test_window_record("w-open", "lib-open", chan_server::WindowKind::Workspace);
        record.hidden = true;
        let conn = || crate::devserver::direct_conn(&origin, "tok").unwrap();
        let open = || mobile_open_existing_window_with_app(app.handle(), &state, "row", &record);

        state.devservers.set("row".into(), conn());
        let (result, ()) = tokio::join!(open(), async {
            entered.notified().await;
            crate::disconnect_devserver(app.handle(), &state, "row").await;
            release.notify_one();
        });
        assert!(result.is_err(), "an Open a disconnect overtook landed");
        assert_eq!(main.url().unwrap(), start);
        assert_eq!(state.committed_url(), Some(start.clone()));
        assert!(state.last_remote_origin_snapshot().is_none());

        state.devservers.set("row".into(), conn());
        let (result, ()) = tokio::join!(open(), async {
            entered.notified().await;
            state.devservers.set("row".into(), conn());
            release.notify_one();
        });
        assert!(result.is_err(), "an Open a replacement overtook landed");
        assert_eq!(main.url().unwrap(), start);
        assert_eq!(state.committed_url(), Some(start.clone()));
        assert!(state.last_remote_origin_snapshot().is_none());

        hold.store(false, Ordering::Release);
        open().await.expect("an Open with nothing in its way lands");
        let shown = main.url().unwrap();
        assert_eq!(shown.origin().ascii_serialization(), origin);
        assert_eq!(state.committed_url(), Some(shown));
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((origin.clone(), "row".to_string()))
        );
        server.abort();
    }

    #[tokio::test]
    async fn mobile_open_devserver_with_app_mints_refreshes_feed_and_navigates() {
        let library_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(library_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();

        let minted_list = Arc::new(std::sync::Mutex::new(
            Vec::<chan_server::WindowRecord>::new(),
        ));
        let minted_post = Arc::clone(&minted_list);
        let minted_get = Arc::clone(&minted_list);

        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::post(
                move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                    let minted = Arc::clone(&minted_post);
                    async move {
                        let mut rec = test_window_record("w-minted", "lib-88", req.kind);
                        rec.prefix = "/terminal".into();
                        rec.workspace_path = req.workspace_path;
                        rec.start_terminal = req.start_terminal;
                        minted.lock().unwrap().push(rec.clone());
                        axum::Json(rec)
                    }
                },
            )
            .get(move || {
                let minted = Arc::clone(&minted_get);
                async move { axum::Json(minted.lock().unwrap().clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let _ = state.embedded.set(embedded);
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-mint");
        state.devservers.set(
            "gw:1".into(),
            crate::devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(std::sync::Mutex::new(
                crate::state::DevserverWindowSnapshot::default(),
            )),
        );
        state
            .devserver_feed
            .set_color("gw:1".into(), Some("#445566".into()));
        state.embedded().unwrap().install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );

        let notified = notify.notified();
        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        mobile_open_devserver_with_app(
            app.handle(),
            &state,
            "gw:1",
            chan_server::WindowKind::Terminal,
            None,
            false,
        )
        .await
        .expect("mint and open devserver window");

        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("refresh fires library_change_notify");
        assert_eq!(
            state
                .devserver_feed
                .record_for_window_id("w-minted")
                .map(|(id, _)| id),
            Some("gw:1".to_string())
        );
        let q = query_map(&main.url().unwrap());
        assert_eq!(q.get("w").map(String::as_str), Some("w-minted"));
        assert_eq!(q.get("kind").map(String::as_str), Some("terminal"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-88"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#445566"));
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((origin, "gw:1".to_string()))
        );

        server.abort();
    }

    #[tokio::test]
    async fn mobile_open_devserver_with_app_preserves_last_remote_origin_on_error() {
        let library_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(library_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(library).await;

        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::post(
                move |axum::Json(req): axum::Json<chan_server::CreateWindow>| async move {
                    let mut rec = test_window_record("w-minted-err", "lib-err", req.kind);
                    rec.prefix = "/terminal".into();
                    axum::Json(rec)
                },
            )
            .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let _ = state.embedded.set(embedded);
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-err");
        let conn = crate::devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "box".into(),
            gateway: Some(Box::new(gw)),
        };
        state.devservers.set("gw:1".into(), conn.clone());

        let app = tauri::test::mock_app();

        // Previously on loopback (None): error before/during navigation leaves None.
        let err = mobile_open_devserver_with_app(
            app.handle(),
            &state,
            "gw:1",
            chan_server::WindowKind::Terminal,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("no webview"), "{err}");
        assert!(state.last_remote_origin_snapshot().is_none());

        // Previously on a remote origin: error leaves prior origin intact.
        let prev = (
            "https://prev.proxy.example".to_string(),
            "gw:prev".to_string(),
        );
        state.set_committed_last_remote_origin(Some(prev.clone()));
        let err = mobile_open_devserver_with_app(
            app.handle(),
            &state,
            "gw:1",
            chan_server::WindowKind::Terminal,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("no webview"), "{err}");
        assert_eq!(state.last_remote_origin_snapshot(), Some(prev.clone()));

        // Failed wireguard::navigate with an active main webview also preserves prior origin.
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("https://prev.proxy.example/notes".parse().unwrap()),
        )
        .build()
        .unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());
        {
            let mut guard = state.store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let mut wg_gw: crate::config::Gateway = serde_json::from_value(serde_json::json!({
                "id": "gw-test",
                "url": "https://id.example",
            }))
            .unwrap();
            wg_gw.wireguard = Some("/nonexistent/client.conf".into());
            cfg.gateways.push(wg_gw);
            guard.save(&cfg).unwrap();
        }
        let access = crate::wireguard::AccessGuard::new(
            &state,
            "gw:1",
            "gw-test",
            state.native_policy_generation("gw:1"),
        )
        .expect("access guard result")
        .expect("configured WireGuard gateway produces access guard");
        let mut wg_conn = conn;
        wg_conn.gateway.as_mut().unwrap().access = Some(access);
        let nav_err = crate::wireguard::navigate(
            app.handle(),
            &state,
            "gw:1",
            &wg_conn,
            main.clone(),
            format!("{origin}/terminal/index.html?w=w-minted-err")
                .parse()
                .unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert!(nav_err.contains("no operation epoch"), "{nav_err}");
        assert_eq!(state.last_remote_origin_snapshot(), Some(prev.clone()));

        // Concurrent navigate_main_to_launcher clears last_remote_origin and stays None if nav fails.
        state
            .listeners_proved
            .store(true, std::sync::atomic::Ordering::Release);
        navigate_main_to_launcher(&main, &state).unwrap();
        assert!(state.last_remote_origin_snapshot().is_none());
        let nav_err = crate::wireguard::navigate(
            app.handle(),
            &state,
            "gw:1",
            &wg_conn,
            main,
            format!("{origin}/terminal/index.html?w=w-minted-err")
                .parse()
                .unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert!(nav_err.contains("no operation epoch"), "{nav_err}");
        assert!(state.last_remote_origin_snapshot().is_none());

        server.abort();
    }

    #[tokio::test]
    async fn wg_proxy_entry_exchange_cookies_and_window_url_e2e() {
        use std::sync::atomic::Ordering;
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let entry_cookies_and_csrf =
            Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
        let windows_store = Arc::new(Mutex::new(Vec::<chan_server::WindowRecord>::new()));
        let peer_port_cell = Arc::new(OnceLock::<u16>::new());

        let ds64 = "d".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(7);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let calls = Arc::clone(&calls);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move |headers: axum::http::HeaderMap,
                          axum::Json(req): axum::Json<serde_json::Value>| {
                        let calls = Arc::clone(&calls);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            let auth = headers
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok());
                            assert_eq!(auth, Some("Bearer pat-f2f4"));
                            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                            calls
                                .lock()
                                .unwrap()
                                .push(format!("POST /mobile/v1/devserver/entry {path}"));
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://alice--dddddddddddd.p1.localtest.me:{port}");
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": format!("entry-cred-secret:{path}"),
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post({
                    let calls = Arc::clone(&calls);
                    move |body: String| {
                        let calls = Arc::clone(&calls);
                        async move {
                            calls.lock().unwrap().push("POST /_chan/entry".into());
                            let cred = url::form_urlencoded::parse(body.as_bytes())
                                .find(|(k, _)| k == "credential")
                                .map(|(_, v)| v.into_owned())
                                .expect("credential form field");
                            let location = cred
                                .strip_prefix("entry-cred-secret:")
                                .expect("expected entry credential prefix")
                                .to_string();
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::SEE_OTHER)
                                .header("location", location)
                                .header(
                                    "set-cookie",
                                    "__Host-devserver_gate=gate-f2f4; Path=/; HttpOnly; Max-Age=120",
                                )
                                .header(
                                    "set-cookie",
                                    "__Host-devserver_csrf=csrf-f2f4; Path=/; Max-Age=120",
                                )
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get({
                    let calls = Arc::clone(&calls);
                    move |headers: axum::http::HeaderMap| {
                        let calls = Arc::clone(&calls);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            assert!(cookie.contains("__Host-devserver_gate=gate-f2f4"));
                            calls.lock().unwrap().push("GET /api/library/workspaces".into());
                            axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post({
                    let calls = Arc::clone(&calls);
                    let entry_cookies_and_csrf = Arc::clone(&entry_cookies_and_csrf);
                    let windows_store = Arc::clone(&windows_store);
                    move |headers: axum::http::HeaderMap,
                          axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let calls = Arc::clone(&calls);
                        let entry_cookies_and_csrf = Arc::clone(&entry_cookies_and_csrf);
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            let csrf = headers
                                .get("x-chan-csrf")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            assert!(cookie
                                .as_deref()
                                .is_some_and(|c| c.contains("__Host-devserver_gate=gate-f2f4")
                                    && c.contains("__Host-devserver_csrf=csrf-f2f4")));
                            assert_eq!(csrf.as_deref(), Some("csrf-f2f4"));
                            entry_cookies_and_csrf.lock().unwrap().push((cookie, csrf));
                            calls.lock().unwrap().push("POST /api/library/windows".into());
                            let mut rec = test_window_record("w-wg-minted", "lib-f2f4", req.kind);
                            rec.prefix = "/terminal".into();
                            rec.workspace_path = req.workspace_path;
                            rec.start_terminal = req.start_terminal;
                            windows_store.lock().unwrap().push(rec.clone());
                            axum::Json(rec)
                        }
                    }
                })
                .get({
                    let calls = Arc::clone(&calls);
                    let windows_store = Arc::clone(&windows_store);
                    move |headers: axum::http::HeaderMap| {
                        let calls = Arc::clone(&calls);
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            assert!(cookie.contains("__Host-devserver_gate=gate-f2f4"));
                            calls.lock().unwrap().push("GET /api/library/windows".into());
                            axum::Json(windows_store.lock().unwrap().clone())
                        }
                    }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get({
                    let calls = Arc::clone(&calls);
                    move |headers: axum::http::HeaderMap| {
                        let calls = Arc::clone(&calls);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            assert!(cookie.contains("__Host-devserver_gate=gate-f2f4"));
                            calls.lock().unwrap().push("GET /api/library/local-color".into());
                            axum::Json(serde_json::json!({ "color": "#336699" }))
                        }
                    }
                }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-f2f4";
        let client_key = crate::wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer = crate::wireguard::tests::start_loopback_peer_forwarder(
            &client_key.public_key,
            axum_addr,
        )
        .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://id.p1.localtest.me:{}", peer.http_port);
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://alice--dddddddddddd.p1.localtest.me:{}",
            peer.http_port
        );

        let ingress = crate::config::WireguardIngress {
            id: "p1".into(),
            endpoint: peer.endpoint.clone(),
            public_key: peer.public_key.clone(),
            hosts: vec![crate::config::WireguardHost {
                name: "*.p1.localtest.me".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }],
        };
        let mut gw_cfg: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![ingress],
        });
        let prepared = crate::wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.client_session_name = "iPhone-WG".into();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            crate::devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![crate::gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "wg-box".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        crate::auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            crate::auth::StoredPat {
                id: "pat-id-f2f4".into(),
                secret: "pat-f2f4".into(),
                label: "f2f4".into(),
                expires_at: String::new(),
            },
        );

        let library_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(library_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);

        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        let synth_id = crate::gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        crate::devserver::with_test_wireguard_http(fabric.proxy_client(), async {
            crate::connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("connect_devserver through WireGuard");
            let notified = notify.notified();
            mobile_open_devserver_with_app(
                app.handle(),
                &state,
                &synth_id,
                chan_server::WindowKind::Terminal,
                None,
                false,
            )
            .await
            .expect("mobile_open_devserver_with_app through WireGuard");
            tokio::time::timeout(std::time::Duration::from_secs(2), notified)
                .await
                .expect("refresh fires library_change_notify");
        })
        .await;

        assert!(peer.hits.load(Ordering::Relaxed) > 0);
        let recorded = calls.lock().unwrap().clone();
        for required in [
            "POST /mobile/v1/devserver/entry /",
            "POST /_chan/entry",
            "GET /api/library/workspaces",
            "POST /api/library/windows",
            "GET /api/library/windows",
            "GET /api/library/local-color",
        ] {
            assert!(
                recorded.iter().any(|c| c == required),
                "missing {required} in {recorded:?}"
            );
        }
        assert_eq!(entry_cookies_and_csrf.lock().unwrap().len(), 1);
        assert!(state
            .devservers
            .get(&synth_id)
            .unwrap()
            .gateway
            .as_ref()
            .unwrap()
            .access
            .is_some());
        assert!(state
            .devserver_feed
            .record_for_window_id("w-wg-minted")
            .is_some());

        let navigated = main.url().unwrap();
        assert_eq!(navigated.origin().ascii_serialization(), proxy_origin);
        assert!(!navigated.as_str().contains("entry-cred-secret"));
        let q = query_map(&navigated);
        assert_eq!(q.get("w").map(String::as_str), Some("w-wg-minted"));
        assert_eq!(q.get("kind").map(String::as_str), Some("terminal"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-f2f4"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#336699"));
        assert_eq!(q.get("client_name").map(String::as_str), Some("iPhone-WG"));
        let holder = q.get("h").expect("holder tag");
        assert_eq!(holder.len(), 32);
        assert!(holder
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        crate::auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server_task.abort();
    }

    #[tokio::test]
    async fn resume_wireguard_multi_gateway_mixed_outcomes_unparks_healthy_and_resyncs_roster() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let roster_hits = Arc::new(AtomicUsize::new(0));
        let roster_hits_r = Arc::clone(&roster_hits);
        let addr_cell = Arc::new(std::sync::OnceLock::<std::net::SocketAddr>::new());
        let addr_cell_r = Arc::clone(&addr_cell);

        let router = axum::Router::new()
            .route(
                "/.well-known/chan-gateway",
                axum::routing::get(move || {
                    let addr = *addr_cell_r.get().expect("addr set");
                    let origin = format!("http://{addr}");
                    async move {
                        axum::Json(serde_json::json!({
                            "kind": "chan-gateway",
                            "api_version": 1,
                            "identity_origin": origin,
                            "mobile_authorize_url": format!("{origin}/mobile/authorize"),
                            "mobile_entry_url": format!("{origin}/mobile/v1/devserver/entry"),
                            "mobile_roster_url": format!("{origin}/mobile/v1/devservers"),
                            "devserver_proxy_origin": "https://proxy.example.test",
                            "devserver_proxy_host_depth": 2,
                        }))
                    }
                }),
            )
            .route(
                "/mobile/v1/devservers",
                axum::routing::get(move || {
                    let hits = Arc::clone(&roster_hits_r);
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({
                            "user_id": uuid::Uuid::from_u128(1),
                            "username": "alice",
                            "devservers": [],
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        addr_cell.set(addr).unwrap();
        let server_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let healthy_conf = dir.path().join("healthy.conf");
        let failing_conf = dir.path().join("failing.conf");
        let priv_key = base64::engine::general_purpose::STANDARD.encode([4u8; 32]);
        let peer_pub = base64::engine::general_purpose::STANDARD.encode([5u8; 32]);
        for path in [&healthy_conf, &failing_conf] {
            std::fs::write(
                path,
                format!(
                    "[Interface]\nPrivateKey = {priv_key}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer_pub}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let healthy_origin = format!("http://{addr}");
        let mut gw_failing: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-failing",
            "url": "https://failing.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw_failing.wireguard = Some(failing_conf.clone());
        gw_failing.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p2.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gw_failing.wireguard_protection = crate::wireguard::prepare(&gw_failing).protection;

        let mut gw_healthy: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-healthy",
            "url": healthy_origin,
            "enabled": true,
        }))
        .unwrap();
        gw_healthy.wireguard = Some(healthy_conf);
        gw_healthy.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gw_healthy.wireguard_protection = crate::wireguard::prepare(&gw_healthy).protection;

        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            // Place gw-failing first to confirm a failure does not skip gw-healthy.
            cfg.gateways.push(gw_failing);
            cfg.gateways.push(gw_healthy);
            guard.save(&cfg).unwrap();
        }

        crate::wireguard::reconcile_saved(&state, "gw-failing").unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-healthy").unwrap();
        fabric.settled().await.unwrap();

        crate::auth::test_gateway_pats().lock().unwrap().insert(
            healthy_origin.clone(),
            crate::auth::StoredPat {
                id: "pat-resume".into(),
                secret: "secret-resume".into(),
                label: "resume".into(),
                expires_at: String::new(),
            },
        );
        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        crate::gateway::connect_gateway(
            app.handle().clone(),
            Arc::clone(&state),
            "gw-healthy".into(),
            false,
        )
        .await
        .expect("connect gw-healthy to start roster poll");

        // Corrupt gw-failing's saved protection before foreground resume so reconcile_saved fails.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways
                .iter_mut()
                .find(|g| g.id == "gw-failing")
                .unwrap()
                .wireguard_protection
                .networks
                .push("not-a-cidr".into());
            guard.save(&cfg).unwrap();
        }

        let healthy_before = fabric.ingress_instances("gw-healthy");
        fabric
            .fail_refresh
            .store(true, std::sync::atomic::Ordering::Relaxed);
        fabric.suspend();
        crate::gateway::set_roster_poll_suspended(&state, true);
        let hits_before = roster_hits.load(Ordering::Relaxed);
        let ticket = fabric.resume_ticket();
        assert!(fabric.resume(ticket));
        let ticket = fabric.resume_ticket();
        let held = fabric.hold_retirement_for_test("gw-failing");
        let first_owner = start_wireguard_recovery(app.handle(), &state, Some(ticket)).unwrap();
        let same_owner = start_wireguard_recovery(app.handle(), &state, Some(ticket)).unwrap();
        assert_eq!(first_owner.len(), 2);
        assert!(
            first_owner
                .iter()
                .zip(&same_owner)
                .all(|(a, b)| a.same_channel(b)),
            "one foreground generation must keep one worker per gateway"
        );
        assert_eq!(state.recovery_jobs.lock().unwrap().len(), 2);
        fabric.queue_proxy_probe_for_test(Ok(true));
        let app_for_resume = app.handle().clone();
        let state_for_resume = Arc::clone(&state);
        let resume = tokio::spawn(async move {
            complete_foreground_resume(&app_for_resume, &state_for_resume, Some(ticket)).await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while fabric
            .require_destination("gw-healthy", "https://box.p1.localtest.me:8080")
            .is_err()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the blocked sibling delayed healthy gateway recovery"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while fabric.refresh_attempts.load(Ordering::Relaxed) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "foreground did not attempt an authenticated refresh"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), resume)
                .await
                .expect("the foreground barrier must not wait for the held gateway")
                .unwrap(),
            ResumeOutcome::Complete
        );
        held.cancel();
        assert_eq!(
            fabric.ingress_instances("gw-healthy"),
            healthy_before,
            "a failed refresh leaves the open ingress in place"
        );

        assert!(
            fabric
                .require_destination("gw-healthy", "https://box.p1.localtest.me:8080")
                .is_ok(),
            "healthy gateway must unpark even when sibling fails reconcile_saved"
        );
        assert_eq!(
            fabric
                .require_destination("gw-failing", "https://box.p2.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: waiting for foreground recovery",
            "failing gateway must stay parked waiting for foreground recovery"
        );
        assert!(!state.gateway_manager.is_roster_poll_suspended());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while roster_hits.load(Ordering::Relaxed) <= hits_before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "foreground resume must trigger roster poll resync"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }

        crate::gateway::cascade_disconnect(
            app.handle(),
            &state,
            "gw-healthy",
            crate::gateway::CascadeReason::UserDisconnect,
        )
        .await;
        assert!(
            !state
                .recovery_jobs
                .lock()
                .unwrap()
                .contains_key("gw-healthy"),
            "disconnect must cancel its recovery worker"
        );
        suspend_mobile(app.handle()).unwrap();
        assert!(
            state.recovery_jobs.lock().unwrap().is_empty(),
            "backgrounding must cancel all remaining recovery workers"
        );
        crate::auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&healthy_origin);
        server_task.abort();
    }

    #[tokio::test]
    async fn resume_wireguard_cancels_when_interleaved_suspend_supersedes_ticket() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let conf = dir.path().join("gw.conf");
        let priv_key = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer_pub = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!(
                "[Interface]\nPrivateKey = {priv_key}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer_pub}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut gw: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-cancel",
            "url": "https://cancel.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw.wireguard = Some(conf);
        gw.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gw.wireguard_protection = crate::wireguard::prepare(&gw).protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, "gw-cancel").unwrap();
        fabric.settled().await.unwrap();

        fabric.suspend();
        crate::gateway::set_roster_poll_suspended(&state, true);
        let stale_ticket = fabric.resume_ticket();
        // Interleaved suspend moves the lifecycle epoch past stale_ticket.
        fabric.suspend();

        let app = tauri::test::mock_app();
        let err = start_wireguard_recovery(app.handle(), &state, Some(stale_ticket))
            .expect_err("interleaved suspend must cancel recovery before scheduling");
        assert!(err.contains("superseded"), "{err}");

        complete_foreground_resume(app.handle(), &state, Some(stale_ticket)).await;
        assert!(
            state.gateway_manager.is_roster_poll_suspended(),
            "superseded foreground resume must leave roster polls suspended"
        );
        assert_eq!(
            fabric
                .require_destination("gw-cancel", "https://box.p1.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: waiting for foreground recovery"
        );
    }

    #[tokio::test]
    async fn complete_foreground_resume_parked_gateway_recovers_on_reconcile_and_after_deny() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let repair_conf = dir.path().join("repair.conf");
        let deny_conf = dir.path().join("deny.conf");
        let priv_key = base64::engine::general_purpose::STANDARD.encode([8u8; 32]);
        let peer_pub = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        for path in [&repair_conf, &deny_conf] {
            std::fs::write(
                path,
                format!(
                    "[Interface]\nPrivateKey = {priv_key}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer_pub}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let mut gw_repair: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-repair",
            "url": "https://repair.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw_repair.wireguard = Some(repair_conf);
        gw_repair.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let valid_repair_protection = crate::wireguard::prepare(&gw_repair).protection;
        gw_repair.wireguard_protection = valid_repair_protection.clone();

        let mut gw_deny: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-deny",
            "url": "https://deny.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw_deny.wireguard = Some(deny_conf);
        gw_deny.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p2.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let valid_deny_protection = crate::wireguard::prepare(&gw_deny).protection;
        gw_deny.wireguard_protection = valid_deny_protection.clone();

        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_repair);
            cfg.gateways.push(gw_deny);
            guard.save(&cfg).unwrap();
        }

        crate::wireguard::reconcile_saved(&state, "gw-repair").unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-deny").unwrap();
        fabric.settled().await.unwrap();

        // Corrupt both gateways' saved protection so foreground reconcile_saved fails transiently.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            for gw in &mut cfg.gateways {
                gw.wireguard_protection.networks.push("not-a-cidr".into());
            }
            guard.save(&cfg).unwrap();
        }

        fabric.suspend();
        // While globally suspended (lifecycle & 1 != 0), deny and reconcile must keep rows parked.
        fabric.deny("gw-deny").unwrap();
        assert_eq!(
            fabric
                .require_destination("gw-deny", "https://box.p2.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: waiting for foreground recovery"
        );

        let ticket = fabric.resume_ticket();
        let app = tauri::test::mock_app();
        complete_foreground_resume(app.handle(), &state, Some(ticket)).await;
        assert_eq!(fabric.resume_ticket() & 1, 0);
        for (gw_id, origin) in [
            ("gw-repair", "https://box.p1.localtest.me:8080"),
            ("gw-deny", "https://box.p2.localtest.me:8080"),
        ] {
            assert_eq!(
                fabric.require_destination(gw_id, origin).unwrap_err(),
                "WireGuard: waiting for foreground recovery",
                "{gw_id} should be parked after failed foreground reconcile_saved"
            );
        }

        // Repair saved protection for both gateways.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways
                .iter_mut()
                .find(|g| g.id == "gw-repair")
                .unwrap()
                .wireguard_protection = valid_repair_protection;
            cfg.gateways
                .iter_mut()
                .find(|g| g.id == "gw-deny")
                .unwrap()
                .wireguard_protection = valid_deny_protection;
            guard.save(&cfg).unwrap();
        }

        // The failed foreground attempt owns a retry after the saved config is repaired.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while fabric
            .require_destination("gw-repair", "https://box.p1.localtest.me:8080")
            .is_err()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "failed foreground recovery was not retried"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        fabric
            .require_destination("gw-repair", "https://box.p1.localtest.me:8080")
            .expect("repaired gateway must unpark on its retry");

        // Path 2: fabric.deny clears row.suspended when not globally suspended, and subsequent
        // reconcile_saved unparks gw-deny cleanly.
        fabric.deny("gw-deny").unwrap();
        fabric.settled_gateway("gw-deny").await.unwrap();
        assert_eq!(
            fabric
                .require_destination("gw-deny", "https://box.p2.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: disconnected"
        );
        crate::wireguard::reconcile_saved(&state, "gw-deny").unwrap();
        fabric.settled_gateway("gw-deny").await.unwrap();
        fabric
            .require_destination("gw-deny", "https://box.p2.localtest.me:8080")
            .expect("denied then reconciled gateway must unpark");
    }

    fn enrolled_two_ingress_gateway_for_mobile(
        id: &str,
        dir: &std::path::Path,
    ) -> crate::config::Gateway {
        use base64::Engine;

        let key = crate::wireguard_keys::generate(dir, id).unwrap();
        let mut gw: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": id,
            "url": "https://gw.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw.wireguard_public_key = Some(key.public_key.clone());
        gw.wireguard_enrolled_key = Some(key.public_key.clone());
        gw.wireguard_key_file = Some(key.path.clone());
        let ingress = |ingress_id: &str, key_byte: u8, port: u16| crate::config::WireguardIngress {
            id: ingress_id.into(),
            endpoint: format!("127.0.0.1:{port}"),
            public_key: base64::engine::general_purpose::STANDARD.encode([key_byte; 32]),
            hosts: vec![crate::config::WireguardHost {
                name: format!("*.{ingress_id}.example.test"),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }],
        };
        gw.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![ingress("p1", 11, 9), ingress("p2", 12, 10)],
        });
        gw.wireguard_protection = crate::wireguard::prepare(&gw).protection;
        gw
    }

    fn push_refresh_script(
        fabric: &crate::wireguard::Fabric,
        ingress_id: &str,
        step: crate::wireguard::ScriptedRefreshStep,
    ) {
        fabric
            .refresh_scripts
            .lock()
            .unwrap()
            .entry(ingress_id.to_string())
            .or_default()
            .push_back(step);
    }

    fn ingress_refresh_calls(fabric: &crate::wireguard::Fabric, ingress_id: &str) -> u64 {
        fabric
            .per_ingress_calls
            .lock()
            .unwrap()
            .get(ingress_id)
            .copied()
            .unwrap_or(0)
    }

    fn select_remote_page<R: tauri::Runtime>(
        window: &tauri::WebviewWindow<R>,
        state: &crate::AppState,
        page_url: &str,
        devserver_id: &str,
    ) {
        let parsed: url::Url = page_url.parse().unwrap();
        let origin = parsed.origin().ascii_serialization();
        let _ = state.claim_async_leave_ticket();
        window.navigate(parsed).unwrap();
        state.set_committed_last_remote_origin(Some((origin, devserver_id.to_string())));
    }

    async fn setup_enrolled_mobile_harness(
        gw_id: &str,
        initial_url: &str,
        with_embedded: bool,
    ) -> (
        tempfile::TempDir,
        tauri::App<tauri::test::MockRuntime>,
        tauri::WebviewWindow<tauri::test::MockRuntime>,
        Arc<crate::AppState>,
        Arc<crate::wireguard::Fabric>,
    ) {
        setup_enrolled_mobile_harness_with_capability(gw_id, initial_url, with_embedded, Ok(()))
            .await
    }

    async fn setup_enrolled_mobile_harness_with_capability(
        gw_id: &str,
        initial_url: &str,
        with_embedded: bool,
        capability: Result<(), String>,
    ) -> (
        tempfile::TempDir,
        tauri::App<tauri::test::MockRuntime>,
        tauri::WebviewWindow<tauri::test::MockRuntime>,
        Arc<crate::AppState>,
        Arc<crate::wireguard::Fabric>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::Fabric::bind().await.unwrap();
        fabric.set_capability(capability);
        fabric
            .probe_unavailable
            .store(true, std::sync::atomic::Ordering::Release);
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let gw = enrolled_two_ingress_gateway_for_mobile(gw_id, dir.path());
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, gw_id).unwrap();
        fabric.settled().await.unwrap();
        if with_embedded {
            let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
                chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
            )
            .await;
            state
                .embedded
                .set(embedded)
                .map_err(|_| "installed")
                .unwrap();
        }
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(&app, "main", initial_url);
        app.manage(Arc::clone(&state));
        (dir, app, window, state, fabric)
    }

    #[tokio::test]
    async fn web_content_termination_before_gateway_registration_waits_for_failure_fallback() {
        let origin = "https://app.p1.example.test";
        let page: url::Url = format!("{origin}/notes?w=w-gw").parse().unwrap();
        let (_dir, app, main, state, _fabric) =
            setup_enrolled_mobile_harness("gw-wake", page.as_str(), true).await;
        let id = crate::gateway::synthesized_row_id("gw-wake", "alice", "p1");
        state.devservers.set(
            id.clone(),
            crate::devserver::direct_conn(origin, "tok").unwrap(),
        );
        state.set_committed_url_for_test(Some(page.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), id)));
        let dead_gen = state.committed_gen();
        let home = mobile_launcher_url(&state).unwrap();
        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        let gate = crate::state::TestBarrier::new();
        state
            .pre_registration_barriers
            .lock()
            .unwrap()
            .insert(None, gate.clone());
        *state.resume_error.lock().unwrap() = Some("worker spawn failed".into());
        let handle = app.handle().clone();
        let resume =
            tokio::spawn(async move { complete_mobile_foreground_resume(&handle, ticket).await });
        tokio::time::timeout(Duration::from_secs(3), gate.wait_reached())
            .await
            .expect("resume reached gateway registration");
        assert!(!state.mobile_suspended.load(SeqCst));
        assert!(state.webview_transport_ready());
        assert!(state.recovery_jobs.lock().unwrap().is_empty());
        assert!(!crate::on_main_web_content_process_terminated_for_app(
            app.handle(),
            &state
        ));
        assert_eq!(
            state.web_content_termination.lock().unwrap().pending_gen,
            Some(dead_gen)
        );
        assert_eq!(main.url().unwrap(), page);
        gate.release();
        assert_eq!(
            resume.await.unwrap().unwrap(),
            ResumeOutcome::RecoveryFailed("worker spawn failed".into())
        );
        assert_eq!(main.url().unwrap(), home);
        assert!(!state.has_pending_web_content_termination());
        assert!(!is_gateway_recovery_in_flight(&state, "gw-wake"));
    }

    #[test]
    fn overlapping_gateway_registrations_release_only_their_foreground_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = crate::AppState::with_store(store);
        let first = GatewayRegistration::begin(&state, 0);
        let second = GatewayRegistration::begin(&state, 0);
        drop(first);
        assert!(is_gateway_recovery_in_flight(&state, "gw-wake"));
        state.suspend_epoch.store(2, SeqCst);
        assert!(!is_gateway_recovery_in_flight(&state, "gw-wake"));
        let next = GatewayRegistration::begin(&state, 2);
        drop(second);
        assert!(is_gateway_recovery_in_flight(&state, "gw-wake"));
        drop(next);
        assert!(!is_gateway_recovery_in_flight(&state, "gw-wake"));
    }

    #[test]
    fn gateway_recovery_prefers_committed_origin_when_webview_url_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = crate::AppState::with_store(store);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let origin = "https://app.p1.example.test";
        let page: url::Url = format!("{origin}/notes").parse().unwrap();
        state.set_committed_url_for_test(Some(page.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "gw:wake:alice:p1".into())));
        let expected = Some(("gw-wake".to_owned(), origin.to_owned()));
        assert_eq!(
            verified_current_gateway_origin(app.handle(), &state),
            expected
        );

        let main = crate::runtime_capability::tests::window_at(&app, "main", "about:blank");
        assert_eq!(
            verified_current_gateway_origin(app.handle(), &state),
            expected
        );
        state.set_committed_url_for_test(None);
        main.navigate(page).unwrap();
        assert_eq!(
            verified_current_gateway_origin(app.handle(), &state),
            expected
        );
    }

    async fn recv_gateway_tap_event(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        gateway_id: &str,
        phase: &str,
    ) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = rx.recv().await.expect("recovery event tap stays open");
                if event["gatewayId"] == gateway_id && event["phase"] == phase {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {gateway_id} {phase} tap event"))
    }

    #[tokio::test]
    async fn mobile_recover_connection_answers_ready_for_healthy_p1_and_times_out_for_silent_p2() {
        use tauri::Listener;

        let p1_url = "https://app.p1.example.test/notes";
        let p2_url = "https://app.p2.example.test/notes";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-e2e", p1_url, false).await;
        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        let p2_started = Arc::new(tokio::sync::Notify::new());
        let p2_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-e2e/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        push_refresh_script(
            &fabric,
            "gw-e2e/p2",
            crate::wireguard::ScriptedRefreshStep {
                started: Some(Arc::clone(&p2_started)),
                gate: Some(Arc::clone(&p2_gate)),
                result: Ok(()),
            },
        );

        select_remote_page(&window, &state, p1_url, "gw:e2e:alice:p1");
        let p1_start = std::time::Instant::now();
        let p1_res =
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await;
        assert_eq!(p1_res, Ok(RecoveryCommandResult::recovered()));
        assert!(
            p1_start.elapsed() < REFRESH_WAIT,
            "healthy p1 stalled for {:?}",
            p1_start.elapsed()
        );
        let ready = recv_gateway_tap_event(&mut tap_rx, "gw-e2e", "ready").await;
        assert_eq!(ready["affectsCurrentPage"], true);
        assert!(heard.lock().unwrap().iter().any(|event| {
            event["gatewayId"] == "gw-e2e"
                && event["phase"] == "ready"
                && event["sequence"] == ready["sequence"]
        }));

        heard.lock().unwrap().clear();
        select_remote_page(&window, &state, p2_url, "gw:e2e:alice:p2");
        let p2_start = std::time::Instant::now();
        let p2_err = mobile_recover_connection(app.handle().clone(), window, app.state())
            .await
            .unwrap_err();
        let p2_elapsed = p2_start.elapsed();
        assert!(p2_err.contains("timed out"), "{p2_err}");
        assert!(
            p2_elapsed >= REFRESH_WAIT.saturating_sub(Duration::from_millis(20)),
            "silent p2 returned too early: {:?}",
            p2_elapsed
        );
        assert!(
            p2_elapsed < REFRESH_WAIT * 3,
            "silent p2 exceeded bounded wait: {:?}",
            p2_elapsed
        );
        let retrying = recv_gateway_tap_event(&mut tap_rx, "gw-e2e", "retrying").await;
        assert_eq!(retrying["affectsCurrentPage"], true);
        assert!(
            heard.lock().unwrap().iter().any(|event| {
                event["gatewayId"] == "gw-e2e"
                    && event["phase"] == "retrying"
                    && event["sequence"] == retrying["sequence"]
            }),
            "page listener must observe retrying before tap delivers it: {:?}",
            heard.lock().unwrap()
        );
        assert!(
            !heard
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["gatewayId"] == "gw-e2e" && event["phase"] == "ready"),
            "silent p2 must never receive a Ready event: {:?}",
            heard.lock().unwrap()
        );

        state.cancel_recovery_jobs();
        p2_gate.close();
    }

    #[tokio::test]
    async fn displaced_command_gated_before_wait_cannot_consume_replacement_or_cache_cooldown() {
        use std::sync::atomic::Ordering;

        let p1_url = "https://app.p1.example.test/notes";
        let p2_url = "https://app.p2.example.test/notes";
        let p2_origin = "https://app.p2.example.test";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-displaced", p2_url, false).await;

        let p2_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-displaced/p2",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: Some(Arc::clone(&p2_gate)),
                result: Ok(()),
            },
        );
        push_refresh_script(
            &fabric,
            "gw-displaced/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );

        let pre_wait = crate::state::TestBarrier::new();
        state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .insert(p2_origin.into(), pre_wait.clone());

        select_remote_page(&window, &state, p2_url, "gw:displaced:alice:p2");
        let p2_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), pre_wait.wait_reached())
            .await
            .expect("p2 command reached pre-wait barrier");

        // Navigate p2 -> p1 and complete p1 under the same foreground epoch.
        select_remote_page(&window, &state, p1_url, "gw:displaced:alice:p1");
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );

        // Navigate p1 -> p2 so the current page matches p2 again, then release displaced p2.
        select_remote_page(&window, &state, p2_url, "gw:displaced:alice:p2");
        pre_wait.release();
        let displaced = tokio::time::timeout(Duration::from_secs(3), p2_task)
            .await
            .expect("displaced p2 command finishes")
            .unwrap()
            .unwrap_err();
        assert!(displaced.contains("superseded"), "{displaced}");

        // Returning to p2 runs a fresh wait on silent p2 (no tooSoon and no cached superseded error).
        let runs_before = state.recovery_runs.load(Ordering::Acquire);
        let fresh_start = std::time::Instant::now();
        let fresh_err =
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err();
        assert!(fresh_err.contains("timed out"), "{fresh_err}");
        assert!(
            fresh_start.elapsed() >= REFRESH_WAIT.saturating_sub(Duration::from_millis(20)),
            "fresh p2 wait returned too early: {:?}",
            fresh_start.elapsed()
        );
        assert_eq!(state.recovery_runs.load(Ordering::Acquire), runs_before + 1);

        // Genuine cooldown for p1 remains intact across p1 -> p2 -> p1.
        select_remote_page(&window, &state, p1_url, "gw:displaced:alice:p1");
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::too_soon())
        );

        state.cancel_recovery_jobs();
        p2_gate.close();
    }

    #[tokio::test]
    async fn delayed_old_command_gated_before_registration_and_launcher_sweep_cannot_displace_current_page(
    ) {
        use std::sync::atomic::Ordering;

        let p1_url = "https://app.p1.example.test/notes";
        let p2_url = "https://app.p2.example.test/notes";
        let p1_origin = "https://app.p1.example.test";
        let p2_origin = "https://app.p2.example.test";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-delayed", p2_url, true).await;

        // Part 1: old p2 command held before entering foreground resume while p1 registers,
        // plus launcher All sweep racing against targeted p1.
        let early_gate = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&early_gate));
        select_remote_page(&window, &state, p2_url, "gw:delayed:alice:p2");
        let p2_early_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.recovery_runs.load(Ordering::Acquire) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("p2 early command started");
        *state.recovery_gate.lock().unwrap() = None;

        let p1_started_1 = Arc::new(tokio::sync::Notify::new());
        let p1_gate_1 = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-delayed/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: Some(Arc::clone(&p1_started_1)),
                gate: Some(Arc::clone(&p1_gate_1)),
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p1_url, "gw:delayed:alice:p1");
        let p1_task_1 = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), p1_started_1.notified())
            .await
            .expect("p1 worker started");
        let (p1_job_id_1, p1_cancel_1) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-delayed").expect("p1 job registered");
            (job.job_id, job.cancel.clone())
        };

        // Release delayed p2 early command: must return superseded without cancelling p1.
        early_gate.notify_one();
        let p2_early_err = tokio::time::timeout(Duration::from_secs(3), p2_early_task)
            .await
            .expect("p2 early task exits")
            .unwrap()
            .unwrap_err();
        assert!(p2_early_err.contains("superseded"), "{p2_early_err}");
        assert!(!p1_cancel_1.is_cancelled());
        assert_eq!(
            state.recovery_jobs.lock().unwrap()["gw-delayed"].job_id,
            p1_job_id_1
        );

        // Launcher All sweep racing against active targeted p1 keeps p1's worker uncancelled.
        let current_ticket = Some(fabric.resume_ticket());
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, current_ticket).await,
            ResumeOutcome::Complete
        );
        assert!(!p1_cancel_1.is_cancelled());
        assert_eq!(
            state.recovery_jobs.lock().unwrap()["gw-delayed"].job_id,
            p1_job_id_1
        );

        p1_gate_1.close();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), p1_task_1)
                .await
                .expect("p1 task finishes")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );

        // Part 2: old p2 command gated at pre-registration barrier (inside
        // start_wireguard_recovery_scoped) while p1 registers; p1 retains worker uncancelled.
        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        state.cancel_recovery_jobs();

        let pre_reg = crate::state::TestBarrier::new();
        state
            .pre_registration_barriers
            .lock()
            .unwrap()
            .insert(Some(p2_origin.into()), pre_reg.clone());
        select_remote_page(&window, &state, p2_url, "gw:delayed:alice:p2");
        let p2_pre_reg_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), pre_reg.wait_reached())
            .await
            .expect("p2 reached pre-registration barrier");

        let p1_started_2 = Arc::new(tokio::sync::Notify::new());
        let p1_gate_2 = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-delayed/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: Some(Arc::clone(&p1_started_2)),
                gate: Some(Arc::clone(&p1_gate_2)),
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p1_url, "gw:delayed:alice:p1");
        let p1_task_2 = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), p1_started_2.notified())
            .await
            .expect("second p1 worker started");
        let (p1_job_id_2, p1_cancel_2) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-delayed").expect("second p1 job registered");
            (job.job_id, job.cancel.clone())
        };

        pre_reg.release();
        let p2_pre_reg_err = tokio::time::timeout(Duration::from_secs(3), p2_pre_reg_task)
            .await
            .expect("p2 pre-reg task exits")
            .unwrap()
            .unwrap_err();
        assert!(p2_pre_reg_err.contains("superseded"), "{p2_pre_reg_err}");
        assert!(!p1_cancel_2.is_cancelled());
        assert_eq!(
            state.recovery_jobs.lock().unwrap()["gw-delayed"].job_id,
            p1_job_id_2
        );
        p1_gate_2.close();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), p1_task_2)
                .await
                .expect("second p1 task finishes")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );

        // Part 3: quick return to healthy page after cancellation is not poisoned, while
        // genuine Ok cooldown still returns TooSoon.
        let p2_cancel_started = Arc::new(tokio::sync::Notify::new());
        let p2_cancel_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-delayed/p2",
            crate::wireguard::ScriptedRefreshStep {
                started: Some(Arc::clone(&p2_cancel_started)),
                gate: Some(Arc::clone(&p2_cancel_gate)),
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p2_url, "gw:delayed:alice:p2");
        let p2_cancelled_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), p2_cancel_started.notified())
            .await
            .expect("p2 cancel worker started");
        state.cancel_recovery_gateway("gw-delayed");
        p2_cancel_gate.close();
        let cancelled_err = tokio::time::timeout(Duration::from_secs(3), p2_cancelled_task)
            .await
            .expect("cancelled p2 finishes")
            .unwrap()
            .unwrap_err();
        assert!(cancelled_err.contains("superseded"), "{cancelled_err}");

        push_refresh_script(
            &fabric,
            "gw-delayed/p2",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered()),
            "cancelled invocation must not poison subsequent recovery on the same page"
        );
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::too_soon()),
            "genuine success cooldown must stay intact"
        );

        // Part 4: an already-published first attempt answer survives a concurrent All sweep
        // that replaces and cancels the finished worker while epoch and page still match.
        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        state.cancel_recovery_jobs();

        push_refresh_script(
            &fabric,
            "gw-delayed/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        push_refresh_script(
            &fabric,
            "gw-delayed/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        let pre_wait_done = crate::state::TestBarrier::new();
        state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .insert(p1_origin.into(), pre_wait_done.clone());
        select_remote_page(&window, &state, p1_url, "gw:delayed:alice:p1");
        let p1_done_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), pre_wait_done.wait_reached())
            .await
            .expect("p1 reached pre-wait barrier");
        let (done_job_id, done_cancel, done_finished) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-delayed").expect("p1 job exists");
            (job.job_id, job.cancel.clone(), Arc::clone(&job.finished))
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while !done_finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("p1 worker finished and published first answer");

        // Concurrent All sweep replaces and cancels the finished worker while page stays on p1.
        start_wireguard_recovery(app.handle(), &state, Some(fabric.resume_ticket())).unwrap();
        assert!(done_cancel.is_cancelled());
        assert_ne!(
            state.recovery_jobs.lock().unwrap()["gw-delayed"].job_id,
            done_job_id
        );
        pre_wait_done.release();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), p1_done_task)
                .await
                .expect("p1 preserves already-published answer")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );

        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn gateway_events_require_verified_origin_and_fence_replaced_workers_at_publication() {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let p1_url = "https://app.p1.example.test/notes";
        let p2_url = "https://app.p2.example.test/notes";
        let stale_lib_url = "https://stale.other.test/page?lib=lib-live-events";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-events", p1_url, true).await;
        let home = mobile_launcher_url(&state).unwrap();
        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        // Positive control: synchronize on tap before switching pages.
        push_refresh_script(
            &fabric,
            "gw-events/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p1_url, "gw:events:alice:p1");
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        let pos_event = recv_gateway_tap_event(&mut tap_rx, "gw-events", "ready").await;
        assert_eq!(pos_event["affectsCurrentPage"], true);
        assert!(heard
            .lock()
            .unwrap()
            .iter()
            .any(|event| event["gatewayId"] == "gw-events" && event["phase"] == "ready"));

        // Case 1: None -> p2 (untargeted worker), error and success independently.
        for fail_case in [true, false] {
            window.navigate(home.clone()).unwrap();
            state.set_committed_last_remote_origin(None);
            suspend_mobile(app.handle()).unwrap();
            let started = Arc::new(tokio::sync::Notify::new());
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let sibling_gate = Arc::new(tokio::sync::Semaphore::new(0));
            push_refresh_script(
                &fabric,
                "gw-events/p1",
                crate::wireguard::ScriptedRefreshStep {
                    started: Some(Arc::clone(&started)),
                    gate: Some(Arc::clone(&gate)),
                    result: if fail_case {
                        Err("untargeted p1 error".into())
                    } else {
                        Ok(())
                    },
                },
            );
            push_refresh_script(
                &fabric,
                "gw-events/p2",
                crate::wireguard::ScriptedRefreshStep {
                    started: None,
                    gate: Some(Arc::clone(&sibling_gate)),
                    result: Ok(()),
                },
            );
            let ticket = foreground_resume_ticket(app.handle()).unwrap();
            assert_eq!(
                complete_mobile_foreground_resume(app.handle(), ticket)
                    .await
                    .unwrap(),
                ResumeOutcome::Complete
            );
            tokio::time::timeout(Duration::from_secs(3), started.notified())
                .await
                .expect("untargeted worker started");
            select_remote_page(&window, &state, p2_url, "gw:events:alice:p2");
            heard.lock().unwrap().clear();
            gate.close();
            if !fail_case {
                sibling_gate.close();
            }
            let expected_phase = if fail_case { "retrying" } else { "ready" };
            let ev = recv_gateway_tap_event(&mut tap_rx, "gw-events", expected_phase).await;
            assert_eq!(
                ev["affectsCurrentPage"], false,
                "None -> p2 ({expected_phase})"
            );
            assert!(
                !heard
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event["gatewayId"] == "gw-events"),
                "None -> p2 ({expected_phase}) leaked to page listener"
            );
            state.cancel_recovery_jobs();
            sibling_gate.close();
        }

        // Case 2: p1 -> p2 (targeted worker), success and error independently.
        for fail_case in [false, true] {
            suspend_mobile(app.handle()).unwrap();
            let ticket = foreground_resume_ticket(app.handle()).unwrap();
            assert_eq!(
                complete_mobile_foreground_resume(app.handle(), ticket)
                    .await
                    .unwrap(),
                ResumeOutcome::Complete
            );
            state.cancel_recovery_jobs();
            drop(state.recovery_event_lock.lock().unwrap());
            while tap_rx.try_recv().is_ok() {}
            let started = Arc::new(tokio::sync::Notify::new());
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            push_refresh_script(
                &fabric,
                "gw-events/p1",
                crate::wireguard::ScriptedRefreshStep {
                    started: Some(Arc::clone(&started)),
                    gate: Some(Arc::clone(&gate)),
                    result: if fail_case {
                        Err("targeted p1 error".into())
                    } else {
                        Ok(())
                    },
                },
            );
            select_remote_page(&window, &state, p1_url, "gw:events:alice:p1");
            let cmd = tokio::spawn({
                let app_handle = app.handle().clone();
                let window = window.clone();
                async move {
                    mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
                }
            });
            tokio::time::timeout(Duration::from_secs(3), started.notified())
                .await
                .expect("targeted p1 started");
            select_remote_page(&window, &state, p2_url, "gw:events:alice:p2");
            heard.lock().unwrap().clear();
            gate.close();
            let expected_phase = if fail_case { "retrying" } else { "ready" };
            let ev = recv_gateway_tap_event(&mut tap_rx, "gw-events", expected_phase).await;
            assert_eq!(
                ev["affectsCurrentPage"], false,
                "p1 -> p2 ({expected_phase})"
            );
            assert!(
                !heard
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event["gatewayId"] == "gw-events"),
                "p1 -> p2 ({expected_phase}) leaked to page listener"
            );
            let _ = tokio::time::timeout(Duration::from_secs(3), cmd).await;
            state.cancel_recovery_jobs();
        }

        // Case 3: stale host carrying live ?lib=lib-... query must not match via
        // resolve_devserver_id_for_window (success and error independently).
        state
            .devserver_feed
            .seed_library_id("gw:events:alice:p1".into(), "lib-live-events".into());
        assert_eq!(
            crate::resolve_devserver_id_for_window(&state, &stale_lib_url.parse().unwrap())
                .as_deref(),
            Some("gw:events:alice:p1"),
            "test setup must exercise the ?lib= fallback path"
        );
        for fail_case in [false, true] {
            suspend_mobile(app.handle()).unwrap();
            let ticket = foreground_resume_ticket(app.handle()).unwrap();
            assert_eq!(
                complete_mobile_foreground_resume(app.handle(), ticket)
                    .await
                    .unwrap(),
                ResumeOutcome::Complete
            );
            state.cancel_recovery_jobs();
            drop(state.recovery_event_lock.lock().unwrap());
            while tap_rx.try_recv().is_ok() {}
            let started = Arc::new(tokio::sync::Notify::new());
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            push_refresh_script(
                &fabric,
                "gw-events/p1",
                crate::wireguard::ScriptedRefreshStep {
                    started: Some(Arc::clone(&started)),
                    gate: Some(Arc::clone(&gate)),
                    result: if fail_case {
                        Err("stale lib p1 error".into())
                    } else {
                        Ok(())
                    },
                },
            );
            select_remote_page(&window, &state, p1_url, "gw:events:alice:p1");
            let cmd = tokio::spawn({
                let app_handle = app.handle().clone();
                let window = window.clone();
                async move {
                    mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
                }
            });
            tokio::time::timeout(Duration::from_secs(3), started.notified())
                .await
                .expect("stale-lib p1 started");
            // Navigate main to a stale host with a live ?lib= query while leaving
            // last_remote_origin pointing at p1.
            window.navigate(stale_lib_url.parse().unwrap()).unwrap();
            heard.lock().unwrap().clear();
            gate.close();
            let expected_phase = if fail_case { "retrying" } else { "ready" };
            let ev = recv_gateway_tap_event(&mut tap_rx, "gw-events", expected_phase).await;
            assert_eq!(
                ev["affectsCurrentPage"], false,
                "stale ?lib= host ({expected_phase})"
            );
            assert!(
                !heard
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event["gatewayId"] == "gw-events"),
                "stale ?lib= host ({expected_phase}) leaked to page listener"
            );
            let _ = tokio::time::timeout(Duration::from_secs(3), cmd).await;
            state.cancel_recovery_jobs();
        }

        // Case 4: p1 -> p2 -> p1 publication fence: stale worker held after its unlocked check,
        // replaced by p2 then navigated back to p1, must emit nothing and bump zero sequence.
        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        state.cancel_recovery_jobs();
        drop(state.recovery_event_lock.lock().unwrap());
        while tap_rx.try_recv().is_ok() {}

        let p1_fence_started = Arc::new(tokio::sync::Notify::new());
        let p1_fence_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-events/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: Some(Arc::clone(&p1_fence_started)),
                gate: Some(Arc::clone(&p1_fence_gate)),
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p1_url, "gw:events:alice:p1");
        let p1_fence_cmd = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), p1_fence_started.notified())
            .await
            .expect("stale p1 worker started");
        let (stale_job_id, stale_finished) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-events").expect("stale p1 job exists");
            (job.job_id, Arc::clone(&job.finished))
        };
        let pre_pub = crate::state::TestBarrier::new();
        state
            .pre_publication_barriers
            .lock()
            .unwrap()
            .insert(stale_job_id, pre_pub.clone());
        p1_fence_gate.close();
        tokio::time::timeout(Duration::from_secs(3), pre_pub.wait_reached())
            .await
            .expect("stale p1 worker reached pre-publication barrier");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), p1_fence_cmd)
                .await
                .expect("p1 cmd finished before publication")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );

        // Replace stale p1 worker via p2 recovery, then navigate back to p1.
        push_refresh_script(
            &fabric,
            "gw-events/p2",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p2_url, "gw:events:alice:p2");
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        let p2_ready = recv_gateway_tap_event(&mut tap_rx, "gw-events", "ready").await;
        assert_eq!(p2_ready["affectsCurrentPage"], true);

        select_remote_page(&window, &state, p1_url, "gw:events:alice:p1");
        while tap_rx.try_recv().is_ok() {}
        heard.lock().unwrap().clear();
        let seq_before = state.recovery_event_sequence.load(Ordering::Acquire);

        pre_pub.release();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !stale_finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stale p1 worker exited after publication fence");

        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before,
            "fenced stale worker must not bump sequence"
        );
        assert!(
            tap_rx.try_recv().is_err(),
            "fenced stale worker must not emit onto tap"
        );
        assert!(
            heard.lock().unwrap().is_empty(),
            "fenced stale worker must not emit to page listener"
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn post_suspend_partial_ingress_refusal_worker_admits_p1_refuses_p2_and_warms_on_wake() {
        let p1_url = "https://app.p1.example.test/notes";
        let p2_url = "https://app.p2.example.test/notes";
        let public_url = "https://public.example.net/notes";
        let (dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-partial", p1_url, true).await;
        let home = mobile_launcher_url(&state).unwrap();
        let mut tap_rx = tap_recovery_events(&state);

        // Suspend, mark p2 closed so foreground reconcile must restart it, and fail only p2.
        window.navigate(home.clone()).unwrap();
        state.set_committed_last_remote_origin(None);
        suspend_mobile(app.handle()).unwrap();
        fabric.mark_closed_for_test("gw-partial", "gw-partial/p2");
        fabric.start_failures.lock().unwrap().insert(
            "gw-partial/p2".into(),
            "simulated p2 stack init failure".into(),
        );

        // All wake from launcher warms healthy p1 and unparks the gateway despite p2's refusal.
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        let wake_ready = recv_gateway_tap_event(&mut tap_rx, "gw-partial", "ready").await;
        assert_eq!(wake_ready["affectsCurrentPage"], false);
        assert!(
            ingress_refresh_calls(&fabric, "gw-partial/p1") >= 1,
            "All wake must warm healthy p1"
        );
        let (_, _, view_refusal) = fabric.view("gw-partial");
        assert!(view_refusal
            .as_deref()
            .is_some_and(|r| r.contains("simulated p2 stack init failure")));
        fabric
            .require_destination("gw-partial", "https://app.p1.example.test")
            .unwrap();
        assert!(fabric
            .require_destination("gw-partial", "https://app.p2.example.test")
            .unwrap_err()
            .contains("simulated p2 stack init failure"));

        // Healthy p1 becomes ready via real worker even though aggregate view reports p2's refusal.
        select_remote_page(&window, &state, p1_url, "gw:partial:alice:p1");
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        let p1_ready = recv_gateway_tap_event(&mut tap_rx, "gw-partial", "ready").await;
        assert_eq!(p1_ready["affectsCurrentPage"], true);
        let calls_after_p1 = ingress_refresh_calls(&fabric, "gw-partial/p1");

        // Refused p2 fails with p2's exact error while still warming healthy p1.
        select_remote_page(&window, &state, p2_url, "gw:partial:alice:p2");
        let p2_err = mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
            .await
            .unwrap_err();
        assert!(
            p2_err.contains("simulated p2 stack init failure"),
            "{p2_err}"
        );
        assert!(
            ingress_refresh_calls(&fabric, "gw-partial/p1") > calls_after_p1,
            "refused p2 attempt must still warm healthy p1"
        );

        // Public host wake succeeds immediately while warming healthy p1.
        select_remote_page(&window, &state, public_url, "gw:partial:alice:pub");
        suspend_mobile(app.handle()).unwrap();
        let calls_before_public_wake = ingress_refresh_calls(&fabric, "gw-partial/p1");
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        let pub_ready = recv_gateway_tap_event(&mut tap_rx, "gw-partial", "ready").await;
        assert_eq!(pub_ready["affectsCurrentPage"], true);
        assert!(
            ingress_refresh_calls(&fabric, "gw-partial/p1") > calls_before_public_wake,
            "public-page foreground wake must warm healthy p1"
        );
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );

        // Whole-gateway refusal (missing key file) still refuses healthy p1.
        suspend_mobile(app.handle()).unwrap();
        {
            let mut guard = state.store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways
                .iter_mut()
                .find(|g| g.id == "gw-partial")
                .unwrap()
                .wireguard_enrollment
                .as_mut()
                .unwrap()
                .key_file = dir.path().join("missing.key");
            guard.save(&cfg).unwrap();
        }
        select_remote_page(&window, &state, p1_url, "gw:partial:alice:p1");
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        let broken_err = mobile_recover_connection(app.handle().clone(), window, app.state())
            .await
            .unwrap_err();
        assert!(!broken_err.is_empty());
        assert!(fabric
            .require_destination("gw-partial", "https://app.p1.example.test")
            .is_err());
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn reconcile_saved_keeps_selected_partial_gateway_page_when_config_unchanged() {
        let p1_url = "https://app.p1.example.test/notes";
        let p1_origin = "https://app.p1.example.test";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-partial-keep", p1_url, true).await;
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                crate::wireguard::invalidate_native(&app_for_invalidate, &state, id, change);
            }));
        restart_listeners(app.handle(), &state).await.unwrap();

        fabric.mark_closed_for_test("gw-partial-keep", "gw-partial-keep/p2");
        fabric.start_failures.lock().unwrap().insert(
            "gw-partial-keep/p2".into(),
            "simulated p2 init failure".into(),
        );
        crate::wireguard::reconcile_saved(&state, "gw-partial-keep").unwrap();
        fabric.settled_gateway("gw-partial-keep").await.unwrap();

        let synth_id = crate::gateway::synthesized_row_id("gw-partial-keep", "alice", "p1");
        select_remote_page(&window, &state, p1_url, &synth_id);
        state.set_committed_url_for_test(Some(p1_url.parse().unwrap()));
        crate::wireguard::select_for_test(&state, &synth_id, p1_origin);
        let gen_before = state.native_policy_generation(&synth_id);

        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        tokio::task::yield_now().await;
        assert_eq!(state.native_policy_generation(&synth_id), gen_before);
        assert_eq!(
            state
                .selected_wireguard_snapshot()
                .as_ref()
                .map(|selected| selected.id.as_str()),
            Some(synth_id.as_str())
        );
        assert_eq!(window.url().unwrap().as_str(), p1_url);
        assert_eq!(
            state
                .last_remote_origin_snapshot()
                .as_ref()
                .map(|(origin, id)| (origin.as_str(), id.as_str())),
            Some((p1_origin, synth_id.as_str()))
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn reconcile_saved_keeps_selected_public_page_when_proxy_unsupported() {
        let public_url = "https://public.example.net/notes";
        let public_origin = "https://public.example.net";
        let (_dir, app, window, state, fabric) = setup_enrolled_mobile_harness_with_capability(
            "gw-unsup-keep",
            public_url,
            true,
            Err("WireGuard requires iOS 17".into()),
        )
        .await;
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                crate::wireguard::invalidate_native(&app_for_invalidate, &state, id, change);
            }));
        restart_listeners(app.handle(), &state).await.unwrap();

        assert!(fabric.capability().is_err());
        let (status, ingresses, refusal) = fabric.view("gw-unsup-keep");
        assert!(status.is_none());
        assert!(ingresses.is_empty());
        assert_eq!(refusal.as_deref(), Some("WireGuard requires iOS 17"));
        fabric
            .require_destination("gw-unsup-keep", public_origin)
            .expect("public destination stays admitted when proxy is unsupported");

        let synth_id = crate::gateway::synthesized_row_id("gw-unsup-keep", "alice", "pub");
        select_remote_page(&window, &state, public_url, &synth_id);
        state.set_committed_url_for_test(Some(public_url.parse().unwrap()));
        crate::wireguard::select_for_test(&state, &synth_id, public_origin);
        let gen_before = state.native_policy_generation(&synth_id);

        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        tokio::task::yield_now().await;
        assert_eq!(state.native_policy_generation(&synth_id), gen_before);
        assert_eq!(
            state
                .selected_wireguard_snapshot()
                .as_ref()
                .map(|selected| selected.id.as_str()),
            Some(synth_id.as_str())
        );
        assert_eq!(window.url().unwrap().as_str(), public_url);
        assert_eq!(
            state
                .last_remote_origin_snapshot()
                .as_ref()
                .map(|(origin, id)| (origin.as_str(), id.as_str())),
            Some((public_origin, synth_id.as_str()))
        );
        let (status_after, ingresses_after, refusal_after) = fabric.view("gw-unsup-keep");
        assert!(status_after.is_none());
        assert!(ingresses_after.is_empty());
        assert_eq!(refusal_after.as_deref(), Some("WireGuard requires iOS 17"));
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn reconcile_saved_evicts_selected_page_when_desired_policy_changes() {
        use base64::Engine;

        let p1_url = "https://app.p1.example.test/notes";
        let p1_origin = "https://app.p1.example.test";
        let public_url = "https://public.example.net/notes";
        let public_origin = "https://public.example.net";

        for (gw_id, unsupported_proxy, disable_gateway) in [
            ("gw-evict-partial", false, false),
            ("gw-evict-unsup-key", true, false),
            ("gw-evict-unsup-off", true, true),
        ] {
            let (page_url, page_origin) = if unsupported_proxy {
                (public_url, public_origin)
            } else {
                (p1_url, p1_origin)
            };
            let capability = if unsupported_proxy {
                Err("WireGuard requires iOS 17".into())
            } else {
                Ok(())
            };
            let (_dir, app, window, state, fabric) =
                setup_enrolled_mobile_harness_with_capability(gw_id, page_url, true, capability)
                    .await;
            let home = mobile_launcher_url(&state).unwrap();
            let app_for_invalidate = app.handle().clone();
            let _ = state
                .gateway_manager
                .transport_invalidate
                .set(Arc::new(move |id, change| {
                    let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                    crate::wireguard::invalidate_native(&app_for_invalidate, &state, id, change);
                }));
            restart_listeners(app.handle(), &state).await.unwrap();

            if unsupported_proxy {
                assert!(fabric.capability().is_err());
                let (status, ingresses, refusal) = fabric.view(gw_id);
                assert!(status.is_none());
                assert!(ingresses.is_empty());
                assert_eq!(refusal.as_deref(), Some("WireGuard requires iOS 17"));
            } else {
                fabric.mark_closed_for_test(gw_id, &format!("{gw_id}/p2"));
                fabric
                    .start_failures
                    .lock()
                    .unwrap()
                    .insert(format!("{gw_id}/p2"), "simulated p2 init failure".into());
                crate::wireguard::reconcile_saved(&state, gw_id).unwrap();
                fabric.settled_gateway(gw_id).await.unwrap();
            }

            let synth_id = crate::gateway::synthesized_row_id(gw_id, "alice", "page");
            select_remote_page(&window, &state, page_url, &synth_id);
            state.set_committed_url_for_test(Some(page_url.parse().unwrap()));
            crate::wireguard::select_for_test(&state, &synth_id, page_origin);
            let gen_before = state.native_policy_generation(&synth_id);

            {
                let mut guard = state.store.lock().unwrap();
                let mut cfg = guard.get().unwrap();
                let gw = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
                if disable_gateway {
                    gw.enabled = false;
                } else {
                    let enrollment = gw.wireguard_enrollment.as_mut().unwrap();
                    enrollment.ingresses[1].public_key =
                        base64::engine::general_purpose::STANDARD.encode([99u8; 32]);
                    gw.wireguard_protection = crate::wireguard::prepare(gw).protection;
                }
                guard.save(&cfg).unwrap();
            }

            crate::wireguard::reconcile_saved(&state, gw_id).unwrap();
            fabric.settled_gateway(gw_id).await.unwrap();

            assert!(
                state.native_policy_generation(&synth_id) > gen_before,
                "{gw_id}: policy change must bump native policy generation"
            );
            assert!(
                state.selected_wireguard_snapshot().is_none(),
                "{gw_id}: policy change must clear selected WireGuard page"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                while !crate::same_page(&window.url().unwrap(), &home) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{gw_id}: policy change must return main to launcher"));
            assert!(state.last_remote_origin_snapshot().is_none());
            state.cancel_recovery_jobs();
        }
    }

    #[tokio::test]
    async fn stale_scope_sample_does_not_supersede_current_recovery_command() {
        use std::sync::atomic::Ordering;

        let p1_url = "https://app.p1.example.test/notes";
        let p2_url = "https://app.p2.example.test/notes";
        let p1_origin = "https://app.p1.example.test";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-stale-scope", p2_url, false).await;

        let after_scope = crate::state::TestBarrier::new();
        state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .insert("after-scope".into(), after_scope.clone());

        select_remote_page(&window, &state, p2_url, "gw:stale-scope:alice:p2");
        let p2_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), after_scope.wait_reached())
            .await
            .expect("p2 paused after scope sample");

        let p1_pre_reg = crate::state::TestBarrier::new();
        state
            .pre_registration_barriers
            .lock()
            .unwrap()
            .insert(Some(p1_origin.into()), p1_pre_reg.clone());
        push_refresh_script(
            &fabric,
            "gw-stale-scope/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p1_url, "gw:stale-scope:alice:p1");
        let p1_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), p1_pre_reg.wait_reached())
            .await
            .expect("p1 reached pre-registration barrier");

        after_scope.release();
        let p2_err = tokio::time::timeout(Duration::from_secs(3), p2_task)
            .await
            .expect("stale p2 command exits")
            .unwrap()
            .unwrap_err();
        assert!(p2_err.contains("superseded"), "{p2_err}");

        let p1_scope = RecoveryScope::Gateway {
            id: "gw-stale-scope".into(),
            origin: p1_origin.into(),
        };
        assert!(
            !state
                .recovery_now
                .lock()
                .unwrap()
                .get(&p1_scope)
                .expect("p1 slot remains registered")
                .superseded
                .load(Ordering::Acquire),
            "stale p2 command must not mark current p1 command superseded"
        );

        p1_pre_reg.release();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), p1_task)
                .await
                .expect("p1 command completes")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );
        assert!(ingress_refresh_calls(&fabric, "gw-stale-scope/p1") >= 1);
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn pre_suspend_recovery_command_does_not_replace_next_foreground_job() {
        use std::sync::atomic::Ordering;

        let p1_url = "https://app.p1.example.test/notes";
        let p1_origin = "https://app.p1.example.test";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-presuspend", p1_url, false).await;

        let gate_a = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&gate_a));
        select_remote_page(&window, &state, p1_url, "gw:presuspend:alice:p1");
        let cmd_a = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while state.recovery_runs.load(Ordering::Acquire) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pre-suspend command A reached recovery_gate");
        *state.recovery_gate.lock().unwrap() = None;

        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        state.cancel_recovery_jobs();

        let b_started = Arc::new(tokio::sync::Notify::new());
        let b_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-presuspend/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: Some(Arc::clone(&b_started)),
                gate: Some(Arc::clone(&b_gate)),
                result: Ok(()),
            },
        );
        let b_pre_wait = crate::state::TestBarrier::new();
        state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .insert(p1_origin.into(), b_pre_wait.clone());

        let cmd_b = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), b_pre_wait.wait_reached())
            .await
            .expect("next foreground command B reached pre_wait barrier");
        tokio::time::timeout(Duration::from_secs(3), b_started.notified())
            .await
            .expect("next foreground command B started worker");
        let (b_job_id, b_cancel) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-presuspend").expect("B job registered");
            (job.job_id, job.cancel.clone())
        };

        gate_a.notify_one();
        let err_a = tokio::time::timeout(Duration::from_secs(3), cmd_a)
            .await
            .expect("pre-suspend command A exits")
            .unwrap()
            .unwrap_err();
        assert!(
            err_a.contains("superseded") && err_a.contains("background transition"),
            "{err_a}"
        );
        assert!(
            !b_cancel.is_cancelled(),
            "stale pre-suspend command must not cancel next foreground worker"
        );
        assert_eq!(
            state.recovery_jobs.lock().unwrap()["gw-presuspend"].job_id,
            b_job_id,
            "stale pre-suspend command must not replace next foreground job_id"
        );

        b_gate.close();
        b_pre_wait.release();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), cmd_b)
                .await
                .expect("next foreground command B finishes")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );

        // Stale foreground resume ticket must not cancel the next generation's listener recovery.
        suspend_mobile(app.handle()).unwrap();
        let stale_ticket = foreground_resume_ticket(app.handle()).unwrap();
        suspend_mobile(app.handle()).unwrap();
        let next_listener_cancel = CancellationToken::new();
        *state.listener_recovery.lock().unwrap() =
            Some((fabric.resume_ticket(), next_listener_cancel.clone()));
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), stale_ticket)
                .await
                .unwrap(),
            ResumeOutcome::Superseded
        );
        assert!(
            !next_listener_cancel.is_cancelled(),
            "stale foreground resume ticket must not cancel next generation listener recovery"
        );
        assert!(state.mobile_suspended.load(Ordering::Acquire));
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn pre_suspend_recovery_command_without_fabric_respects_parity_epoch_and_keeps_listener_recovery(
    ) {
        use std::sync::atomic::Ordering;

        let p1_url = "https://app.p1.example.test/notes";
        let p1_origin = "https://app.p1.example.test";
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(&app, "main", p1_url);
        app.manage(Arc::clone(&state));
        assert!(state.gateway_manager.fabric.get().is_none());
        assert_eq!(state.suspend_epoch.load(Ordering::Acquire), 0);

        let gate_a = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&gate_a));
        select_remote_page(&window, &state, p1_url, "gw:nofab:alice:p1");
        let cmd_a = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while state.recovery_runs.load(Ordering::Acquire) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pre-suspend command A reached recovery_gate");
        *state.recovery_gate.lock().unwrap() = None;

        suspend_mobile(app.handle()).unwrap();
        let suspended_epoch = state.suspend_epoch.load(Ordering::Acquire);
        assert_eq!(suspended_epoch & 1, 1, "suspended epoch must be odd");
        assert!(state.mobile_suspended.load(Ordering::Acquire));

        let while_suspended =
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err();
        assert!(while_suspended.contains("suspended"), "{while_suspended}");

        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        let resumed_epoch = state.suspend_epoch.load(Ordering::Acquire);
        assert_eq!(resumed_epoch, suspended_epoch & !1);
        assert_eq!(resumed_epoch & 1, 0, "foreground epoch must be even");
        assert_ne!(resumed_epoch, 0);
        assert!(!state.mobile_suspended.load(Ordering::Acquire));

        let next_listener_cancel = CancellationToken::new();
        *state.listener_recovery.lock().unwrap() =
            Some((resumed_epoch, next_listener_cancel.clone()));

        gate_a.notify_one();
        let err_a = tokio::time::timeout(Duration::from_secs(3), cmd_a)
            .await
            .expect("pre-suspend command A exits")
            .unwrap()
            .unwrap_err();
        assert!(
            err_a.contains("superseded") && err_a.contains("background transition"),
            "{err_a}"
        );
        assert!(
            !next_listener_cancel.is_cancelled(),
            "stale pre-suspend command must not cancel next generation listener recovery"
        );

        // Stale command reaching complete_foreground_resume_inner after restart_listeners
        // must also leave the next generation's listener recovery intact.
        let scope = RecoveryScope::Gateway {
            id: "gw-nofab".into(),
            origin: p1_origin.into(),
        };
        let stale_inner = complete_foreground_resume_inner(
            app.handle(),
            &state,
            None,
            Some(0),
            &scope,
            true,
            None,
            true,
        )
        .await;
        assert!(
            matches!(
                stale_inner,
                ForegroundResumeInner::Superseded(ref msg) if msg.contains("background transition")
            ),
            "expected superseded inner resume"
        );
        assert!(
            !next_listener_cancel.is_cancelled(),
            "stale inner resume must check expected suspend epoch before cancelling listener recovery"
        );
        state.cancel_listener_recovery();

        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn finished_worker_answer_survives_replacement_after_initial_empty_read() {
        use std::sync::atomic::Ordering;

        let p1_url = "https://app.p1.example.test/notes";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-empty-read", p1_url, false).await;

        let worker_started = Arc::new(tokio::sync::Notify::new());
        let worker_gate = Arc::new(tokio::sync::Semaphore::new(0));
        push_refresh_script(
            &fabric,
            "gw-empty-read/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: Some(Arc::clone(&worker_started)),
                gate: Some(Arc::clone(&worker_gate)),
                result: Ok(()),
            },
        );
        let after_empty = crate::state::TestBarrier::new();
        state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .insert("after-empty-read".into(), after_empty.clone());

        select_remote_page(&window, &state, p1_url, "gw:empty-read:alice:p1");
        let cmd = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), after_empty.wait_reached())
            .await
            .expect("command reached after-empty-read barrier");
        tokio::time::timeout(Duration::from_secs(3), worker_started.notified())
            .await
            .expect("worker reached refresh gate");
        let (orig_job_id, orig_cancel, orig_finished) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-empty-read").expect("original job registered");
            (job.job_id, job.cancel.clone(), Arc::clone(&job.finished))
        };

        worker_gate.close();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !orig_finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker published Ok and finished");

        push_refresh_script(
            &fabric,
            "gw-empty-read/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, Some(fabric.resume_ticket())).await,
            ResumeOutcome::Complete
        );
        assert!(orig_cancel.is_cancelled());
        assert_ne!(
            state.recovery_jobs.lock().unwrap()["gw-empty-read"].job_id,
            orig_job_id
        );

        after_empty.release();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), cmd)
                .await
                .expect("command preserves finished worker answer")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn suspend_during_event_lookup_suppresses_stale_ready_delivery() {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let p1_url = "https://app.p1.example.test/notes";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-evt-suspend", p1_url, false).await;
        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        push_refresh_script(
            &fabric,
            "gw-evt-suspend/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        let lookup_barrier = crate::state::TestBarrier::new();
        state
            .event_lookup_barriers
            .lock()
            .unwrap()
            .insert("gw-evt-suspend".into(), lookup_barrier.clone());

        select_remote_page(&window, &state, p1_url, "gw:evt-suspend:alice:p1");
        let cmd = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), lookup_barrier.wait_reached())
            .await
            .expect("emitter paused after window.url() lookup");
        let job_finished =
            Arc::clone(&state.recovery_jobs.lock().unwrap()["gw-evt-suspend"].finished);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), cmd)
                .await
                .expect("command settled before event lookup release")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );
        assert!(
            ingress_refresh_calls(&fabric, "gw-evt-suspend/p1") >= 1,
            "worker must complete p1 refresh and pause on Ready emission"
        );

        while tap_rx.try_recv().is_ok() {}
        heard.lock().unwrap().clear();
        let seq_before = state.recovery_event_sequence.load(Ordering::Acquire);

        suspend_mobile(app.handle()).unwrap();
        assert!(state.mobile_suspended.load(Ordering::Acquire));

        lookup_barrier.release();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !job_finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker exited without deadlock after suspend");

        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before,
            "suspended emitter must not advance recovery event sequence"
        );
        assert!(
            tap_rx.try_recv().is_err(),
            "suspended emitter must not deliver to recovery event tap"
        );
        assert!(
            heard.lock().unwrap().is_empty(),
            "suspended emitter must not deliver stale Ready event to page listener: {:?}",
            heard.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn cancellation_during_event_lookup_suppresses_stale_ready_delivery() {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let p1_url = "https://app.p1.example.test/notes";
        let p2_url = "https://app.p2.example.test/notes";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-evt-cancel", p1_url, false).await;
        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        // Part 1: direct gateway cancellation while emitter is paused after window.url().
        push_refresh_script(
            &fabric,
            "gw-evt-cancel/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        let cancel_barrier = crate::state::TestBarrier::new();
        state
            .event_lookup_barriers
            .lock()
            .unwrap()
            .insert("gw-evt-cancel".into(), cancel_barrier.clone());

        select_remote_page(&window, &state, p1_url, "gw:evt-cancel:alice:p1");
        let cmd1 = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), cancel_barrier.wait_reached())
            .await
            .expect("first emitter paused after window.url() lookup");
        let job1_finished =
            Arc::clone(&state.recovery_jobs.lock().unwrap()["gw-evt-cancel"].finished);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), cmd1)
                .await
                .expect("first command settled")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );

        while tap_rx.try_recv().is_ok() {}
        heard.lock().unwrap().clear();
        let seq_before_cancel = state.recovery_event_sequence.load(Ordering::Acquire);

        state.cancel_recovery_gateway("gw-evt-cancel");
        cancel_barrier.release();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !job1_finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled worker exited without deadlock");

        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before_cancel
        );
        assert!(tap_rx.try_recv().is_err());
        assert!(heard.lock().unwrap().is_empty());

        // Part 2: job replacement while emitter is paused after window.url(),
        // followed by return to p1.
        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        state.cancel_recovery_jobs();

        push_refresh_script(
            &fabric,
            "gw-evt-cancel/p1",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        let replace_barrier = crate::state::TestBarrier::new();
        state
            .event_lookup_barriers
            .lock()
            .unwrap()
            .insert("gw-evt-cancel".into(), replace_barrier.clone());

        select_remote_page(&window, &state, p1_url, "gw:evt-cancel:alice:p1");
        let cmd2 = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), replace_barrier.wait_reached())
            .await
            .expect("second emitter paused after window.url() lookup");
        let job2_finished =
            Arc::clone(&state.recovery_jobs.lock().unwrap()["gw-evt-cancel"].finished);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), cmd2)
                .await
                .expect("second command settled")
                .unwrap(),
            Ok(RecoveryCommandResult::recovered())
        );

        push_refresh_script(
            &fabric,
            "gw-evt-cancel/p2",
            crate::wireguard::ScriptedRefreshStep {
                started: None,
                gate: None,
                result: Ok(()),
            },
        );
        select_remote_page(&window, &state, p2_url, "gw:evt-cancel:alice:p2");
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        let p2_ready = recv_gateway_tap_event(&mut tap_rx, "gw-evt-cancel", "ready").await;
        assert_eq!(p2_ready["affectsCurrentPage"], true);

        select_remote_page(&window, &state, p1_url, "gw:evt-cancel:alice:p1");
        while tap_rx.try_recv().is_ok() {}
        heard.lock().unwrap().clear();
        let seq_before_replace = state.recovery_event_sequence.load(Ordering::Acquire);

        replace_barrier.release();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !job2_finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("replaced worker exited without deadlock");

        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before_replace
        );
        assert!(tap_rx.try_recv().is_err());
        assert!(heard.lock().unwrap().is_empty());
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn recovery_event_listener_observes_event_before_tap_delivery() {
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let _main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));

        let tap_rx = Arc::new(std::sync::Mutex::new(tap_recovery_events(&state)));
        let tap_in_listener = Arc::clone(&tap_rx);
        let tap_was_empty_during_listener = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tap_empty_flag = Arc::clone(&tap_was_empty_during_listener);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            let empty = tap_in_listener.lock().unwrap().try_recv().is_err();
            tap_empty_flag.store(empty, std::sync::atomic::Ordering::Release);
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Connecting,
            RecoveryImpact::CurrentPage,
            None,
            false,
            None,
        )
        .await;

        assert!(
            tap_was_empty_during_listener.load(std::sync::atomic::Ordering::Acquire),
            "tap must be empty while the event listener runs"
        );
        let tapped = tap_rx
            .lock()
            .unwrap()
            .try_recv()
            .expect("tap received event");
        assert_eq!(tapped["affectsCurrentPage"], true);
        let observed = heard.lock().unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0]["sequence"], tapped["sequence"]);
        assert_eq!(observed[0]["phase"], "connecting");
    }

    #[tokio::test]
    async fn pre_suspend_command_after_page_check_keeps_next_listener_recovery() {
        use std::sync::atomic::Ordering;

        let p1_url = "https://app.p1.example.test/notes";
        let (_dir, app, window, state, fabric) =
            setup_enrolled_mobile_harness("gw-listener-fence", p1_url, false).await;
        let after_page_check = crate::state::TestBarrier::new();
        state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .insert("after-resume-page-check".into(), after_page_check.clone());

        select_remote_page(&window, &state, p1_url, "gw:listener-fence:alice:p1");
        let cmd_a = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), after_page_check.wait_reached())
            .await
            .expect("command A paused after verified page lookup");

        suspend_mobile(app.handle()).unwrap();
        assert!(state.mobile_suspended.load(Ordering::Acquire));
        let next_listener_cancel = CancellationToken::new();
        *state.listener_recovery.lock().unwrap() =
            Some((fabric.resume_ticket(), next_listener_cancel.clone()));

        after_page_check.release();
        let err_a = tokio::time::timeout(Duration::from_secs(3), cmd_a)
            .await
            .expect("superseded command A exits")
            .unwrap()
            .unwrap_err();
        assert!(
            err_a.contains("superseded") && err_a.contains("background transition"),
            "{err_a}"
        );
        assert!(
            !next_listener_cancel.is_cancelled(),
            "stale command paused after page lookup must not cancel next listener recovery"
        );
        assert!(
            state.listener_recovery.lock().unwrap().is_some(),
            "next generation listener recovery slot must stay installed"
        );

        assert!(
            !retry_listeners(app.handle(), &state, Some(0), 0, true, None, true),
            "stale generation must not replace next generation listener recovery"
        );
        assert!(
            !next_listener_cancel.is_cancelled(),
            "stale retry_listeners call must not cancel next generation listener recovery"
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn suspend_during_listener_event_lookup_suppresses_stale_delivery() {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));

        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        // Part 1: ListenersReady emitted after an embedded restart.
        state
            .embedded()
            .unwrap()
            .fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        let listeners_barrier = crate::state::TestBarrier::new();
        state
            .event_lookup_barriers
            .lock()
            .unwrap()
            .insert("listeners".into(), listeners_barrier.clone());

        let restart_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let state = Arc::clone(&state);
            async move { restart_listeners(&app_handle, &state).await }
        });
        tokio::time::timeout(Duration::from_secs(3), listeners_barrier.wait_reached())
            .await
            .expect("ListenersReady emitter paused after window.url() lookup");

        while tap_rx.try_recv().is_ok() {}
        heard.lock().unwrap().clear();
        let seq_before = state.recovery_event_sequence.load(Ordering::Acquire);

        suspend_mobile(app.handle()).unwrap();
        listeners_barrier.release();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), restart_task)
                .await
                .expect("restart_listeners finishes after release")
                .unwrap(),
            Ok(())
        );
        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before,
            "suspended ListenersReady must not advance sequence"
        );
        assert!(
            tap_rx.try_recv().is_err(),
            "suspended ListenersReady must not reach tap"
        );
        assert!(
            heard.lock().unwrap().is_empty(),
            "suspended ListenersReady must not reach listener: {:?}",
            heard.lock().unwrap()
        );

        // Part 2: Retrying emitted on listener proof failure during foreground resume.
        let remote = "https://proxy.example.test/page?lib=lib-example";
        window.navigate(remote.parse().unwrap()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        state
            .embedded()
            .unwrap()
            .fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        state.last_listener_restart.lock().unwrap().1 = Some(std::time::Instant::now());
        let retrying_barrier = crate::state::TestBarrier::new();
        state
            .event_lookup_barriers
            .lock()
            .unwrap()
            .insert("current-page".into(), retrying_barrier.clone());

        let resume_task = tokio::spawn({
            let app_handle = app.handle().clone();
            async move { complete_mobile_foreground_resume(&app_handle, ticket).await }
        });
        tokio::time::timeout(Duration::from_secs(3), retrying_barrier.wait_reached())
            .await
            .expect("Retrying emitter paused after window.url() lookup");

        while tap_rx.try_recv().is_ok() {}
        heard.lock().unwrap().clear();
        let seq_before_retry = state.recovery_event_sequence.load(Ordering::Acquire);

        suspend_mobile(app.handle()).unwrap();
        retrying_barrier.release();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), resume_task)
                .await
                .expect("foreground resume finishes after release")
                .unwrap(),
            Ok(ResumeOutcome::RecoveryFailed(_))
        ));
        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before_retry,
            "suspended listener Retrying must not advance sequence"
        );
        assert!(
            tap_rx.try_recv().is_err(),
            "suspended listener Retrying must not reach tap"
        );
        assert!(
            heard.lock().unwrap().is_empty(),
            "suspended listener Retrying must not reach listener: {:?}",
            heard.lock().unwrap()
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn suspend_and_cancel_serialize_with_in_flight_recovery_event_delivery() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let _window = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));

        type ListenerGate = (mpsc::Sender<()>, mpsc::Receiver<()>);
        let gate: Arc<std::sync::Mutex<Option<ListenerGate>>> =
            Arc::new(std::sync::Mutex::new(None));
        let gate_for_listener = Arc::clone(&gate);
        app.listen("mobile-recovery-state", move |_event| {
            if let Some((entered_tx, release_rx)) = gate_for_listener.lock().unwrap().take() {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        // Part 1: suspend_mobile blocks behind an emitter holding recovery_event_lock.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *gate.lock().unwrap() = Some((entered_tx, release_rx));
        let epoch_before = state.suspend_epoch.load(Ordering::Acquire);

        let emitter = std::thread::spawn({
            let app_handle = app.handle().clone();
            let state = Arc::clone(&state);
            move || {
                futures::executor::block_on(emit_recovery_state(
                    &app_handle,
                    &state,
                    RecoveryPhase::Connecting,
                    RecoveryImpact::CurrentPage,
                    None,
                    false,
                    Some(RecoveryEventFence::SuspendEpoch(epoch_before)),
                ));
            }
        });
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("emitter entered listener inside recovery_event_lock");

        let suspend_done = Arc::new(AtomicBool::new(false));
        let (suspend_started_tx, suspend_started_rx) = mpsc::channel();
        let (suspend_done_tx, suspend_done_rx) = mpsc::channel();
        let suspender = std::thread::spawn({
            let app_handle = app.handle().clone();
            let suspend_done = Arc::clone(&suspend_done);
            move || {
                let _ = suspend_started_tx.send(());
                suspend_mobile(&app_handle).unwrap();
                suspend_done.store(true, Ordering::Release);
                let _ = suspend_done_tx.send(());
            }
        });
        suspend_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("suspend_mobile thread started");
        let wait_suspend_contended = std::time::Instant::now();
        loop {
            let blocked = matches!(
                state.listener_proof_epoch.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            if blocked {
                break;
            }
            assert!(
                !suspend_done.load(Ordering::Acquire),
                "suspend_mobile finished without waiting for in-flight recovery event delivery"
            );
            assert!(
                wait_suspend_contended.elapsed() < Duration::from_secs(2),
                "suspend_mobile did not enter recovery_event_lock contention"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(
            matches!(
                suspend_done_rx.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "suspend_mobile must wait for in-flight recovery event delivery"
        );
        assert!(matches!(
            state.listener_proof_epoch.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        assert!(!suspend_done.load(Ordering::Acquire));
        assert!(
            !state.mobile_suspended.load(Ordering::Acquire),
            "suspend_mobile must not flip mobile_suspended while emitter holds recovery_event_lock"
        );
        assert_eq!(state.suspend_epoch.load(Ordering::Acquire), epoch_before);

        release_tx.send(()).unwrap();
        emitter.join().unwrap();
        suspend_done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("suspend_mobile completes once emitter releases recovery_event_lock");
        suspender.join().unwrap();
        assert!(suspend_done.load(Ordering::Acquire));
        assert!(state.mobile_suspended.load(Ordering::Acquire));
        assert_ne!(state.suspend_epoch.load(Ordering::Acquire), epoch_before);

        // Part 2: cancel_recovery_gateway also blocks behind an in-flight emitter.
        let (_first_tx, first_rx) = watch::channel(None);
        let job_cancel = CancellationToken::new();
        state.recovery_jobs.lock().unwrap().insert(
            "gw-serialize".into(),
            RecoveryJob {
                job_id: 1,
                generation: 0,
                suspend_epoch: state.suspend_epoch.load(Ordering::Acquire),
                target_origin: None,
                cancel: job_cancel.clone(),
                first: first_rx,
                finished: Arc::new(AtomicBool::new(false)),
            },
        );
        let (entered2_tx, entered2_rx) = mpsc::channel();
        let (release2_tx, release2_rx) = mpsc::channel();
        *gate.lock().unwrap() = Some((entered2_tx, release2_rx));
        let cur_epoch = state.suspend_epoch.load(Ordering::Acquire);

        let emitter2 = std::thread::spawn({
            let app_handle = app.handle().clone();
            let state = Arc::clone(&state);
            move || {
                futures::executor::block_on(emit_recovery_state(
                    &app_handle,
                    &state,
                    RecoveryPhase::Retrying,
                    RecoveryImpact::CurrentPage,
                    Some("retry"),
                    false,
                    Some(RecoveryEventFence::SuspendEpoch(cur_epoch)),
                ));
            }
        });
        entered2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("second emitter entered listener inside recovery_event_lock");

        let cancel_done = Arc::new(AtomicBool::new(false));
        let (cancel_started_tx, cancel_started_rx) = mpsc::channel();
        let (cancel_done_tx, cancel_done_rx) = mpsc::channel();
        let canceller = std::thread::spawn({
            let state = Arc::clone(&state);
            let cancel_done = Arc::clone(&cancel_done);
            move || {
                let _ = cancel_started_tx.send(());
                state.cancel_recovery_gateway("gw-serialize");
                cancel_done.store(true, Ordering::Release);
                let _ = cancel_done_tx.send(());
            }
        });
        cancel_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancel_recovery_gateway thread started");
        let wait_cancel_contended = std::time::Instant::now();
        loop {
            let blocked = matches!(
                state.recovery_jobs.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            if blocked {
                break;
            }
            assert!(
                !cancel_done.load(Ordering::Acquire),
                "cancel_recovery_gateway finished without waiting for in-flight recovery event delivery"
            );
            assert!(
                wait_cancel_contended.elapsed() < Duration::from_secs(2),
                "cancel_recovery_gateway did not enter recovery_event_lock contention"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(
            matches!(
                cancel_done_rx.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "cancel_recovery_gateway must wait for in-flight recovery event delivery"
        );
        assert!(matches!(
            state.recovery_jobs.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        assert!(!cancel_done.load(Ordering::Acquire));
        assert!(
            !job_cancel.is_cancelled(),
            "cancel_recovery_gateway must not cancel job while emitter holds recovery_event_lock"
        );

        release2_tx.send(()).unwrap();
        emitter2.join().unwrap();
        cancel_done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("cancel_recovery_gateway completes once emitter releases recovery_event_lock");
        canceller.join().unwrap();
        assert!(cancel_done.load(Ordering::Acquire));
        assert!(job_cancel.is_cancelled());
    }

    #[tokio::test]
    async fn foreground_resume_ticket_without_fabric_is_superseded_by_suspend_before_poll() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let _window = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        assert!(state.gateway_manager.fabric.get().is_none());

        suspend_mobile(app.handle()).unwrap();
        let stale_ticket = foreground_resume_ticket(app.handle()).unwrap();

        // A later suspend before polling supersedes the minted ticket even without a fabric.
        suspend_mobile(app.handle()).unwrap();
        let suspended_epoch = state.suspend_epoch.load(Ordering::Acquire);
        let next_cancel = CancellationToken::new();
        *state.listener_recovery.lock().unwrap() = Some((suspended_epoch, next_cancel.clone()));

        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), stale_ticket)
                .await
                .unwrap(),
            ResumeOutcome::Superseded
        );
        assert!(state.mobile_suspended.load(Ordering::Acquire));
        assert_eq!(state.suspend_epoch.load(Ordering::Acquire), suspended_epoch);
        assert!(!next_cancel.is_cancelled());

        let fresh_ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), fresh_ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        assert!(!state.mobile_suspended.load(Ordering::Acquire));
        assert_eq!(
            state.suspend_epoch.load(Ordering::Acquire),
            suspended_epoch & !1
        );
        assert!(next_cancel.is_cancelled());

        let fg_ticket = foreground_resume_ticket(app.handle()).unwrap();
        suspend_mobile(app.handle()).unwrap();
        let later_suspended_epoch = state.suspend_epoch.load(Ordering::Acquire);
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), fg_ticket)
                .await
                .unwrap(),
            ResumeOutcome::Superseded
        );
        assert!(state.mobile_suspended.load(Ordering::Acquire));
        assert_eq!(
            state.suspend_epoch.load(Ordering::Acquire),
            later_suspended_epoch
        );
    }

    #[tokio::test]
    async fn failed_resume_commits_poll_pause_before_spawning_listener_retry() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));

        let mut pace = state.devserver_feed.probe_pace();
        assert!(!crate::gateway::is_roster_poll_suspended(&state));
        assert!(pace.borrow().focused);

        // Part 1: foreground recovery pauses polls and lowers focus before the
        // spawned retry worker runs, so the failing caller cannot clobber the
        // resumed state if it finishes after the retry succeeds.
        state
            .embedded()
            .unwrap()
            .fail_next_probe_for_test(ErrorKind::WouldBlock);
        let after_spawn = crate::state::TestBarrier::new();
        state
            .pre_wait_barriers
            .lock()
            .unwrap()
            .insert("after-retry-listeners-spawn".into(), after_spawn.clone());

        let cmd = tokio::spawn({
            let app_handle = app.handle().clone();
            let window = window.clone();
            async move {
                mobile_recover_connection(app_handle.clone(), window, app_handle.state()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), after_spawn.wait_reached())
            .await
            .expect("failing command paused after registering listener retry");
        assert!(
            crate::gateway::is_roster_poll_suspended(&state),
            "retry registration must pause roster polling before returning"
        );
        assert!(
            !pace.borrow().focused,
            "retry registration must lower devserver feed focus before returning"
        );

        tokio::time::timeout(Duration::from_secs(5), pace.wait_for(|p| p.focused))
            .await
            .expect("spawned retry worker completes resume before failing caller resumes")
            .unwrap();
        assert!(!crate::gateway::is_roster_poll_suspended(&state));
        assert!(pace.borrow().focused);

        after_spawn.release();
        let cmd_err = tokio::time::timeout(Duration::from_secs(3), cmd)
            .await
            .expect("failing command finishes after barrier release")
            .unwrap()
            .unwrap_err();
        assert!(cmd_err.contains("unknown"), "{cmd_err}");
        assert!(
            !crate::gateway::is_roster_poll_suspended(&state),
            "late failing command must not re-pause roster polling after retry succeeded"
        );
        assert!(
            pace.borrow().focused,
            "late failing command must not lower devserver feed focus after retry succeeded"
        );

        // Part 2: suspended-to-foreground resume keeps the resumed state when
        // the failing resume caller finishes after its retry worker succeeds.
        suspend_mobile(app.handle()).unwrap();
        assert!(crate::gateway::is_roster_poll_suspended(&state));
        assert!(!pace.borrow().focused);
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        state
            .embedded()
            .unwrap()
            .fail_next_probe_for_test(ErrorKind::WouldBlock);
        let after_resume_spawn = crate::state::TestBarrier::new();
        state.pre_wait_barriers.lock().unwrap().insert(
            "after-retry-listeners-spawn".into(),
            after_resume_spawn.clone(),
        );

        let resume = tokio::spawn({
            let app_handle = app.handle().clone();
            async move { complete_mobile_foreground_resume(&app_handle, ticket).await }
        });
        tokio::time::timeout(Duration::from_secs(3), after_resume_spawn.wait_reached())
            .await
            .expect("failing foreground resume paused after registering listener retry");
        assert!(crate::gateway::is_roster_poll_suspended(&state));
        assert!(!pace.borrow().focused);

        tokio::time::timeout(Duration::from_secs(5), pace.wait_for(|p| p.focused))
            .await
            .expect("spawned retry worker completes foreground resume")
            .unwrap();
        assert!(!state.mobile_suspended.load(Ordering::Acquire));
        assert!(!crate::gateway::is_roster_poll_suspended(&state));
        assert!(pace.borrow().focused);

        after_resume_spawn.release();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), resume)
                .await
                .expect("failing foreground resume finishes after barrier release")
                .unwrap(),
            Ok(ResumeOutcome::RecoveryFailed(_))
        ));
        assert!(!state.mobile_suspended.load(Ordering::Acquire));
        assert!(
            !crate::gateway::is_roster_poll_suspended(&state),
            "late failing foreground resume must not re-pause roster polling"
        );
        assert!(
            pace.borrow().focused,
            "late failing foreground resume must not lower devserver feed focus"
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn restart_listeners_for_epoch_rejects_stale_suspend_epoch_before_probe_and_commit() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let _window = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));

        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        let stale_epoch = state.suspend_epoch.load(Ordering::Acquire);
        suspend_mobile(app.handle()).unwrap();
        assert!(!state.listeners_proved.load(Ordering::Acquire));
        while tap_rx.try_recv().is_ok() {}
        heard.lock().unwrap().clear();
        let seq_before = state.recovery_event_sequence.load(Ordering::Acquire);

        // Part 1a: a stale suspend epoch fails before committing proof or emitting.
        let err = restart_listeners_for_epoch(app.handle(), &state, Some(stale_epoch))
            .await
            .unwrap_err();
        assert!(err.contains("superseded"), "{err}");
        assert!(!state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before
        );
        assert!(tap_rx.try_recv().is_err());
        assert!(heard.lock().unwrap().is_empty());

        // Part 1b: a stale suspend epoch returns before probing or rotating listeners.
        let server = state.embedded().unwrap();
        let old_bearer = server.launcher_token();
        server.fail_next_probe_for_test(ErrorKind::TimedOut);
        let err = restart_listeners_for_epoch(app.handle(), &state, Some(stale_epoch))
            .await
            .unwrap_err();
        assert!(err.contains("superseded"), "{err}");
        assert_eq!(
            server.launcher_token(),
            old_bearer,
            "stale proof must reject before probing or rotating bearer"
        );
        assert!(state.last_listener_restart.lock().unwrap().1.is_none());
        assert!(!state.listeners_proved.load(Ordering::Acquire));
        assert!(
            server.probe_listener().await.is_err(),
            "queued probe failure must remain unconsumed by rejected stale proof"
        );

        // Part 2: an epoch change after entry (even without incrementing
        // listener_proof_epoch) fails before committing listeners_proved.
        let active_epoch = state.suspend_epoch.load(Ordering::Acquire);
        let proof_lock = state.listener_recovery_lock.lock().await;
        let proof_started = state.listener_probe_started.notified();
        let probe_task = tokio::spawn({
            let app_handle = app.handle().clone();
            let state = Arc::clone(&state);
            async move { restart_listeners_for_epoch(&app_handle, &state, Some(active_epoch)).await }
        });
        tokio::time::timeout(Duration::from_secs(3), proof_started)
            .await
            .expect("proof passed entry check and waited on listener_recovery_lock");
        state
            .suspend_epoch
            .store(active_epoch & !1, Ordering::Release);
        drop(proof_lock);
        let commit_err = tokio::time::timeout(Duration::from_secs(3), probe_task)
            .await
            .expect("proof finishes after lock release")
            .unwrap()
            .unwrap_err();
        assert!(commit_err.contains("superseded"), "{commit_err}");
        assert!(
            !state.listeners_proved.load(Ordering::Acquire),
            "stale suspend epoch at commit must not mark listeners proved"
        );
        assert_eq!(
            state.recovery_event_sequence.load(Ordering::Acquire),
            seq_before
        );
        assert!(tap_rx.try_recv().is_err());
        assert!(heard.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replaced_transport_redial_requires_explicit_ack_except_for_legacy_boot_ipc_and_handles_reconcile(
    ) {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://direct-ack.example";
        let page_url: url::Url = format!("{origin}/notes?w=w1").parse().unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", page_url.as_str());
        state.devservers.set(
            "dev-ack".into(),
            crate::devserver::direct_conn(origin, "tok").unwrap(),
        );
        state.set_committed_url_for_test(Some(page_url.clone()));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-ack".into())));
        // Record a pre-0.140 version hint while document_support remains
        // Unregistered: dispatch-ACK must remain disabled.
        state.record_remote_origin_version(origin.to_string(), "0.139.0".to_string());
        let gen1 = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen: gen1,
            navigation_epoch: state.navigation_epoch(),
            origin: origin.into(),
            target: crate::state::PageTransportTarget::Direct {
                devserver_id: "dev-ack".into(),
            },
            proxy_generation: 0,
            ingress_instance: None,
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: false,
            pending_ready_clear: false,
        });

        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::DirectRemote {
                id: "dev-ack",
                origin,
            },
            None,
            true,
            None,
        )
        .await;
        {
            let events = heard.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["phase"], "ready");
            assert_eq!(events[0]["replaced"], true);
            assert_eq!(events[0]["replacementGeneration"], 1);
        }
        {
            let transport = state.main_transport_state.lock().unwrap();
            let st = transport.as_ref().unwrap();
            assert_eq!(st.ready_replacement_generation, 1);
            assert_eq!(
                st.acknowledged_generation, 0,
                "Unregistered with legacy version hint must never dispatch-ACK"
            );
        }

        // Late preflight registration receives the pending generation and keeps
        // acknowledged_generation unadvanced until explicit JS ACK.
        let reg = crate::close_preflight::close_preflight_register_impl(
            &state,
            "doc-late".into(),
            1,
            true,
            None,
        )
        .unwrap();
        assert_eq!(reg.replacement_generation, 1);
        assert!(reg.latest_ready_sequence.is_some());
        assert_eq!(
            state
                .main_transport_state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .acknowledged_generation,
            0
        );
        crate::close_preflight::close_preflight_register_impl(
            &state,
            "doc-late".into(),
            1,
            true,
            Some(1),
        )
        .unwrap();
        assert_eq!(
            state
                .main_transport_state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .acknowledged_generation,
            1
        );

        // Failed emit schedules bounded fenced retries without advancing
        // acknowledged_generation on a Registered document.
        heard.lock().unwrap().clear();
        fail_next_recovery_emits_for_test(&state, 1);
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::DirectRemote {
                id: "dev-ack",
                origin,
            },
            None,
            true,
            None,
        )
        .await;
        assert!(
            heard.lock().unwrap().is_empty(),
            "injected emit failure must suppress immediate delivery"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while heard.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fenced retry delivers Ready after initial emit failure");
        {
            let events = heard.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["replaced"], true);
            assert_eq!(events[0]["replacementGeneration"], 2);
        }
        assert_eq!(
            state
                .main_transport_state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .acknowledged_generation,
            1
        );
        crate::close_preflight::close_preflight_register_impl(
            &state,
            "doc-late".into(),
            1,
            true,
            Some(2),
        )
        .unwrap();
        heard.lock().unwrap().clear();
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::DirectRemote {
                id: "dev-ack",
                origin,
            },
            None,
            false,
            None,
        )
        .await;
        {
            let events = heard.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["replaced"], false);
            assert!(events[0]["replacementGeneration"].is_null());
        }

        // Part B: positive LegacyBootIpc test; Ok(()) emit advances
        // acknowledged_generation so a subsequent healthy Ready does not redial.
        crate::commit_navigation(app.handle(), &state, &page_url, None);
        assert_eq!(
            crate::close_preflight::record_native_vocabulary(&state, None),
            crate::close_preflight::DocumentSupport::LegacyBootIpc
        );
        let gen2 = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen: gen2,
            navigation_epoch: state.navigation_epoch(),
            origin: origin.into(),
            target: crate::state::PageTransportTarget::Direct {
                devserver_id: "dev-ack".into(),
            },
            proxy_generation: 0,
            ingress_instance: None,
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: false,
            pending_ready_clear: false,
        });
        heard.lock().unwrap().clear();
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::DirectRemote {
                id: "dev-ack",
                origin,
            },
            None,
            true,
            None,
        )
        .await;
        assert_eq!(
            state
                .main_transport_state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .acknowledged_generation,
            1
        );
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::DirectRemote {
                id: "dev-ack",
                origin,
            },
            None,
            false,
            None,
        )
        .await;
        {
            let events = heard.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["replaced"], true);
            assert_eq!(events[0]["replacementGeneration"], 1);
            assert_eq!(events[1]["replaced"], false);
            assert!(events[1]["replacementGeneration"].is_null());
        }

        // Part C: on_transport_reconciled detects an advanced WireGuard ingress
        // instance, bumps ready_replacement_generation, and emits Ready with
        // replaced: true and replacementGeneration: 1.
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let gw_id = "gw-reconcile";
        let client_key = crate::wireguard_keys::generate(dir.path(), gw_id).unwrap();
        let peer_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();
        let peer = crate::wireguard::tests::start_loopback_peer_forwarder(
            &client_key.public_key,
            peer_addr,
        )
        .await;
        let gw_origin = format!(
            "http://alice--aaaaaaaaaaaa.p1.localtest.me:{}",
            peer.http_port
        );
        let gw_page: url::Url = format!("{gw_origin}/notes?w=w-gw").parse().unwrap();
        let mut gw_cfg: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gw_id,
            "url": format!("http://{peer_addr}"),
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![crate::config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![crate::config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = crate::wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, gw_id).unwrap();
        fabric.settled_gateway(gw_id).await.unwrap();
        let live_instance = fabric
            .target_ingress_instance(gw_id, &gw_origin)
            .expect("live WireGuard ingress instance");
        assert!(live_instance >= 1);

        let synth_id = crate::gateway::synthesized_row_id(gw_id, "alice", &"a".repeat(64));
        main.navigate(gw_page.clone()).unwrap();
        state.set_committed_url_for_test(Some(gw_page));
        state.set_committed_last_remote_origin(Some((gw_origin.clone(), synth_id)));
        let gen3 = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen: gen3,
            navigation_epoch: state.navigation_epoch(),
            origin: gw_origin.clone(),
            target: crate::state::PageTransportTarget::Gateway {
                gateway_id: gw_id.into(),
            },
            proxy_generation: fabric.proxy_listener_generation(),
            ingress_instance: Some(live_instance - 1),
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: false,
            pending_ready_clear: false,
        });
        state.mobile_suspended.store(false, Ordering::Release);
        let mut tap_rx = tap_recovery_events(&state);

        on_transport_reconciled(app.handle(), gw_id);
        let ev = tokio::time::timeout(Duration::from_secs(2), tap_rx.recv())
            .await
            .expect("on_transport_reconciled emits Ready")
            .unwrap();
        assert_eq!(ev["phase"], "ready");
        assert_eq!(ev["replaced"], true);
        assert_eq!(ev["replacementGeneration"], 1);
        assert_eq!(
            state
                .main_transport_state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .ingress_instance,
            Some(live_instance)
        );
    }

    #[tokio::test]
    async fn retry_listeners_releases_recovery_event_lock_before_pausing_polls() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        // Hold gateway_manager.state while retry_listeners(..., pause_polls = true)
        // runs on a worker thread. The worker installs its listener_recovery slot
        // under recovery_event_lock, releases recovery_event_lock, and then blocks
        // on gateway_manager.state inside set_roster_poll_suspended.
        let gw_guard = state.gateway_manager.lock_state_for_test();
        let app_handle = app.handle().clone();
        let worker_state = Arc::clone(&state);
        let worker = std::thread::spawn(move || {
            retry_listeners(&app_handle, &worker_state, Some(0), 0, false, None, true)
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state.listener_recovery.lock().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "retry_listeners did not install listener_recovery slot before timeout"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Give the worker a moment to exit the recovery_event_lock scope and
        // park on gateway_manager.state.
        let mut released = false;
        while std::time::Instant::now() < deadline {
            if state.recovery_event_lock.try_lock().is_ok() {
                released = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            released,
            "recovery_event_lock must be released while retry_listeners waits on gateway_manager.state"
        );
        assert!(
            !worker.is_finished(),
            "retry_listeners must still be waiting on gateway_manager.state"
        );

        drop(gw_guard);
        assert!(worker.join().expect("worker did not panic"));
        assert!(crate::gateway::is_roster_poll_suspended(&state));

        // Repeat for the AlreadyRunning path (same generation): holding
        // gateway_manager.state still leaves recovery_event_lock free, and a
        // raced cancellation before pausing skips re-pausing polls.
        crate::gateway::set_roster_poll_suspended(&state, false);
        let gw_guard = state.gateway_manager.lock_state_for_test();
        let app_handle = app.handle().clone();
        let worker_state = Arc::clone(&state);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker2 = std::thread::spawn(move || {
            let _ = started_tx.send(());
            retry_listeners(&app_handle, &worker_state, Some(0), 0, false, None, true)
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Wait until worker2 is parked on gateway_manager.state (after dropping
        // recovery_event_lock). Acquiring recovery_event_lock succeeds without
        // blocking against gw_guard.
        let _events = state.recovery_event_lock.lock().unwrap();
        drop(_events);
        drop(gw_guard);
        assert!(worker2.join().expect("worker2 did not panic"));
        assert!(crate::gateway::is_roster_poll_suspended(&state));

        state.cancel_listener_recovery();
    }

    #[tokio::test]
    async fn gateway_proxy_restart_on_vetoed_leave_emits_deduped_ready_and_clears_after_ack() {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let gw_id = "gw-veto";
        let client_key = crate::wireguard_keys::generate(dir.path(), gw_id).unwrap();
        let peer_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();
        let peer = crate::wireguard::tests::start_loopback_peer_forwarder(
            &client_key.public_key,
            peer_addr,
        )
        .await;
        let gw_origin = format!(
            "http://alice--aaaaaaaaaaaa.p1.localtest.me:{}",
            peer.http_port
        );
        let gw_page: url::Url = format!("{gw_origin}/notes?w=w-gw").parse().unwrap();
        let mut gw_cfg: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gw_id,
            "url": format!("http://{peer_addr}"),
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![crate::config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![crate::config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = crate::wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, gw_id).unwrap();
        fabric.settled_gateway(gw_id).await.unwrap();
        let live_instance = fabric
            .target_ingress_instance(gw_id, &gw_origin)
            .expect("live WireGuard ingress instance");

        let synth_id = crate::gateway::synthesized_row_id(gw_id, "alice", &"a".repeat(64));
        let _main = crate::runtime_capability::tests::window_at(&app, "main", gw_page.as_str());
        state.set_committed_url_for_test(Some(gw_page));
        state.set_committed_last_remote_origin(Some((gw_origin.clone(), synth_id)));
        crate::close_preflight::close_preflight_register_impl(
            &state,
            "doc-gw-veto".into(),
            1,
            true,
            None,
        )
        .unwrap();
        let committed_gen = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen,
            navigation_epoch: state.navigation_epoch(),
            origin: gw_origin.clone(),
            target: crate::state::PageTransportTarget::Gateway {
                gateway_id: gw_id.into(),
            },
            proxy_generation: fabric.proxy_listener_generation(),
            ingress_instance: Some(live_instance),
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: true,
            pending_ready_clear: false,
        });
        state.mobile_suspended.store(false, Ordering::Release);
        state.listeners_proved.store(true, Ordering::Release);

        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        // Queue a failing proxy probe so ensure_computers_listener_for_leave
        // restarts the proxy listener while the leave is later vetoed.
        fabric.queue_proxy_probe_for_test(Ok(false));
        ensure_computers_listener_for_leave(app.handle(), &state)
            .await
            .unwrap();

        {
            let events = heard.lock().unwrap();
            let ready = events
                .iter()
                .find(|ev| ev["phase"] == "ready")
                .expect("proxy restart on gateway page must emit page-scoped Ready");
            assert_eq!(ready["affectsCurrentPage"], true);
            assert_eq!(ready["gatewayId"], gw_id);
            assert_eq!(ready["replaced"], true);
            assert_eq!(ready["replacementGeneration"], 1);
        }

        // Repeat Ready before JS ACK keeps replacementGeneration deduped at 1.
        heard.lock().unwrap().clear();
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::Gateway {
                id: gw_id,
                origin: Some(&gw_origin),
            },
            None,
            false,
            None,
        )
        .await;
        {
            let events = heard.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["replaced"], true);
            assert_eq!(events[0]["replacementGeneration"], 1);
        }

        // After JS acknowledges generation 1, a subsequent Ready reports replaced: false.
        crate::close_preflight::close_preflight_register_impl(
            &state,
            "doc-gw-veto".into(),
            1,
            true,
            Some(1),
        )
        .unwrap();
        heard.lock().unwrap().clear();
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::Gateway {
                id: gw_id,
                origin: Some(&gw_origin),
            },
            None,
            false,
            None,
        )
        .await;
        {
            let events = heard.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["replaced"], false);
            assert!(events[0]["replacementGeneration"].is_null());
        }
    }

    #[tokio::test]
    async fn first_observed_gateway_ingress_marks_pending_replacement_in_reconcile_and_emit() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let gw_id = "gw-first-inst";
        let client_key = crate::wireguard_keys::generate(dir.path(), gw_id).unwrap();
        let peer_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();
        let peer = crate::wireguard::tests::start_loopback_peer_forwarder(
            &client_key.public_key,
            peer_addr,
        )
        .await;
        let gw_origin = format!(
            "http://alice--bbbbbbbbbbbb.p1.localtest.me:{}",
            peer.http_port
        );
        let gw_page: url::Url = format!("{gw_origin}/notes?w=w-first").parse().unwrap();
        let mut gw_cfg: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gw_id,
            "url": format!("http://{peer_addr}"),
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![crate::config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![crate::config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = crate::wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, gw_id).unwrap();
        fabric.settled_gateway(gw_id).await.unwrap();
        let live_instance = fabric
            .target_ingress_instance(gw_id, &gw_origin)
            .expect("live WireGuard ingress instance");

        let synth_id = crate::gateway::synthesized_row_id(gw_id, "alice", &"b".repeat(64));
        let _main = crate::runtime_capability::tests::window_at(&app, "main", gw_page.as_str());
        state.set_committed_url_for_test(Some(gw_page));
        state.set_committed_last_remote_origin(Some((gw_origin.clone(), synth_id)));
        state.mobile_suspended.store(false, Ordering::Release);
        let committed_gen = state.committed_gen();
        let mut tap_rx = tap_recovery_events(&state);

        // Case A: on_transport_reconciled handles None -> Some(live_instance).
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen,
            navigation_epoch: state.navigation_epoch(),
            origin: gw_origin.clone(),
            target: crate::state::PageTransportTarget::Gateway {
                gateway_id: gw_id.into(),
            },
            proxy_generation: fabric.proxy_listener_generation(),
            ingress_instance: None,
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: true,
            pending_ready_clear: false,
        });
        on_transport_reconciled(app.handle(), gw_id);
        let ev = tokio::time::timeout(Duration::from_secs(2), tap_rx.recv())
            .await
            .expect("first observed ingress via on_transport_reconciled emits Ready")
            .unwrap();
        assert_eq!(ev["phase"], "ready");
        assert_eq!(ev["replaced"], true);
        assert_eq!(ev["replacementGeneration"], 1);
        {
            let st = state.main_transport_state.lock().unwrap();
            let st = st.as_ref().unwrap();
            assert_eq!(st.ingress_instance, Some(live_instance));
            assert_eq!(st.ready_replacement_generation, 1);
        }

        // Case B: emit_recovery_state handles None -> Some(live_instance).
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen,
            navigation_epoch: state.navigation_epoch(),
            origin: gw_origin.clone(),
            target: crate::state::PageTransportTarget::Gateway {
                gateway_id: gw_id.into(),
            },
            proxy_generation: fabric.proxy_listener_generation(),
            ingress_instance: None,
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: true,
            pending_ready_clear: false,
        });
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Ready,
            RecoveryImpact::Gateway {
                id: gw_id,
                origin: Some(&gw_origin),
            },
            None,
            false,
            None,
        )
        .await;
        let ev2 = tap_rx
            .try_recv()
            .expect("first observed ingress via emit_recovery_state emits Ready");
        assert_eq!(ev2["phase"], "ready");
        assert_eq!(ev2["replaced"], true);
        assert_eq!(ev2["replacementGeneration"], 1);
        {
            let st = state.main_transport_state.lock().unwrap();
            let st = st.as_ref().unwrap();
            assert_eq!(st.ingress_instance, Some(live_instance));
            assert_eq!(st.ready_replacement_generation, 1);
        }
    }

    #[tokio::test]
    async fn embedded_only_repair_on_direct_page_emits_ready_without_replacement() {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://direct-embed-only.example";
        let page_url: url::Url = format!("{origin}/notes?w=w1").parse().unwrap();
        state.devservers.set(
            "dev-direct-emb".into(),
            crate::devserver::direct_conn(origin, "tok").unwrap(),
        );
        let _main = crate::runtime_capability::tests::window_at(&app, "main", page_url.as_str());
        state.set_committed_url_for_test(Some(page_url));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-direct-emb".into())));
        let committed_gen = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen,
            navigation_epoch: state.navigation_epoch(),
            origin: origin.into(),
            target: crate::state::PageTransportTarget::Direct {
                devserver_id: "dev-direct-emb".into(),
            },
            proxy_generation: fabric.proxy_listener_generation(),
            ingress_instance: None,
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: true,
            pending_ready_clear: false,
        });
        state.mobile_suspended.store(false, Ordering::Release);
        state.listeners_proved.store(true, Ordering::Release);

        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        // Proxy stays healthy; only embedded listener requires restart.
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = crate::embedded::bind_test_port_with_retry(addr).unwrap();
        fabric.queue_proxy_probe_for_test(Ok(true));

        restart_listeners(app.handle(), &state).await.unwrap();
        drop(blocker);

        let events = heard.lock().unwrap();
        let ready = events
            .iter()
            .find(|ev| ev["phase"] == "ready")
            .expect("embedded-only repair on direct page must emit Ready");
        assert_eq!(ready["affectsCurrentPage"], true);
        assert!(ready["gatewayId"].is_null());
        assert_eq!(ready["replaced"], false);
        assert!(ready["replacementGeneration"].is_null());
        assert!(
            state
                .main_transport_state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .latest_ready_sequence
                .is_none(),
            "non-replacement Ready must not overwrite latest_ready_sequence"
        );
    }

    #[tokio::test]
    async fn suspended_proxy_repair_emits_zero_events_and_flushes_ready_on_foreground_resume() {
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://suspended-repair.example";
        let page_url: url::Url = format!("{origin}/notes?w=w1").parse().unwrap();
        state.devservers.set(
            "dev-susp".into(),
            crate::devserver::direct_conn(origin, "tok").unwrap(),
        );
        let _main = crate::runtime_capability::tests::window_at(&app, "main", page_url.as_str());
        state.set_committed_url_for_test(Some(page_url));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-susp".into())));
        crate::close_preflight::close_preflight_register_impl(
            &state,
            "doc-susp".into(),
            1,
            true,
            None,
        )
        .unwrap();
        let committed_gen = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen,
            navigation_epoch: state.navigation_epoch(),
            origin: origin.into(),
            target: crate::state::PageTransportTarget::Direct {
                devserver_id: "dev-susp".into(),
            },
            proxy_generation: fabric.proxy_listener_generation(),
            ingress_instance: None,
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: true,
            pending_ready_clear: false,
        });

        suspend_mobile(app.handle()).unwrap();
        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        // Non-parking proxy repair while suspended records owed replacement
        // without emitting or evicting the mounted remote editor.
        fabric.queue_proxy_probe_for_test(Ok(false));
        restart_listeners_for_epoch_inner(app.handle(), &state, None, false)
            .await
            .unwrap();
        assert!(
            heard.lock().unwrap().is_empty(),
            "suspended proxy repair must emit zero events"
        );
        assert!(
            tap_rx.try_recv().is_err(),
            "suspended proxy repair must tap zero events"
        );
        {
            let transport = state.main_transport_state.lock().unwrap();
            let st = transport.as_ref().unwrap();
            assert_eq!(st.ready_replacement_generation, 1);
            assert_eq!(st.acknowledged_generation, 0);
        }

        // Foreground resume flushes Ready(replaced: true, replacementGeneration: 1).
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        let outcome = complete_mobile_foreground_resume(app.handle(), ticket)
            .await
            .unwrap();
        assert_eq!(outcome, ResumeOutcome::Complete);

        let events = heard.lock().unwrap();
        let ready = events
            .iter()
            .find(|ev| ev["phase"] == "ready")
            .expect("complete_mobile_foreground_resume must flush owed Ready");
        assert_eq!(ready["affectsCurrentPage"], true);
        assert_eq!(ready["replaced"], true);
        assert_eq!(ready["replacementGeneration"], 1);
    }

    #[tokio::test]
    async fn retry_listeners_stale_pause_cannot_overtake_foreground_resume_unpause() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        // Hold gateway_manager.state while retry_listeners(..., pause_polls = true)
        // installs its token under recovery_event_lock, releases
        // recovery_event_lock, and blocks at pause_polls_if_token_active.
        let gw_guard = state.gateway_manager.lock_state_for_test();
        let app_handle = app.handle().clone();
        let worker_state = Arc::clone(&state);
        let worker = std::thread::spawn(move || {
            retry_listeners(&app_handle, &worker_state, Some(0), 0, false, None, true)
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state.listener_recovery.lock().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Confirm recovery_event_lock is free while gateway_manager.state is held
        // (zero lock cycle between recovery_event_lock and gateway_manager.state).
        while state.recovery_event_lock.try_lock().is_err() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Foreground resume cancels the retry token under recovery_event_lock
        // while worker is parked on gateway_manager.state, then releases the
        // lock and unpauses polls.
        {
            let _events = state.recovery_event_lock.lock().unwrap();
            state.cancel_listener_recovery();
        }
        drop(gw_guard);

        assert!(worker.join().expect("worker did not panic"));
        assert!(crate::gateway::unpause_polls_if_foreground(
            &state,
            0,
            Some(0)
        ));
        assert!(
            !crate::gateway::is_roster_poll_suspended(&state),
            "cancelled retry token must not leave roster polls paused"
        );
        assert!(
            state.devserver_feed.probe_pace().borrow().focused,
            "cancelled retry token must not leave devserver feed unfocused"
        );

        // Also prove the reverse arrival order: foreground resume unpauses
        // BEFORE the stale token reaches pause_polls_if_token_active directly.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(!crate::gateway::pause_polls_if_token_active(
            &state, &cancelled
        ));
        assert!(!crate::gateway::is_roster_poll_suspended(&state));
        assert!(state.devserver_feed.probe_pace().borrow().focused);
    }

    #[tokio::test]
    async fn suspended_embedded_only_repair_flushes_non_replacement_ready_on_foreground_resume() {
        use std::sync::atomic::Ordering;
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let origin = "https://direct-embed-suspend.example";
        let page_url: url::Url = format!("{origin}/notes?w=w1").parse().unwrap();
        state.devservers.set(
            "dev-direct-susp".into(),
            crate::devserver::direct_conn(origin, "tok").unwrap(),
        );
        let _main = crate::runtime_capability::tests::window_at(&app, "main", page_url.as_str());
        state.set_committed_url_for_test(Some(page_url));
        state.set_committed_last_remote_origin(Some((origin.into(), "dev-direct-susp".into())));
        crate::close_preflight::close_preflight_register_impl(
            &state,
            "doc-direct-susp".into(),
            1,
            true,
            None,
        )
        .unwrap();
        let committed_gen = state.committed_gen();
        *state.main_transport_state.lock().unwrap() = Some(crate::state::PageTransportState {
            committed_gen,
            navigation_epoch: state.navigation_epoch(),
            origin: origin.into(),
            target: crate::state::PageTransportTarget::Direct {
                devserver_id: "dev-direct-susp".into(),
            },
            proxy_generation: fabric.proxy_listener_generation(),
            ingress_instance: None,
            ready_replacement_generation: 0,
            acknowledged_generation: 0,
            latest_ready_sequence: None,
            js_listener_ready: true,
            pending_ready_clear: false,
        });

        suspend_mobile(app.handle()).unwrap();
        assert!(state.mobile_suspended.load(Ordering::Acquire));

        let mut tap_rx = tap_recovery_events(&state);
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });

        // Proxy stays healthy while suspended; only embedded listener repairs.
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = crate::embedded::bind_test_port_with_retry(addr).unwrap();
        fabric.queue_proxy_probe_for_test(Ok(true));

        restart_listeners_for_epoch_inner(app.handle(), &state, None, false)
            .await
            .unwrap();
        drop(blocker);

        assert!(
            heard.lock().unwrap().is_empty(),
            "suspended embedded-only repair must emit zero events before resume"
        );
        assert!(tap_rx.try_recv().is_err());
        {
            let transport = state.main_transport_state.lock().unwrap();
            let st = transport.as_ref().unwrap();
            assert_eq!(st.ready_replacement_generation, 0);
            assert!(
                st.pending_ready_clear,
                "suspended embedded-only repair must retain owed non-replacement clear"
            );
        }

        // Foreground resume flushes Ready { affectsCurrentPage: true, replaced: false }.
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        let outcome = complete_mobile_foreground_resume(app.handle(), ticket)
            .await
            .unwrap();
        assert_eq!(outcome, ResumeOutcome::Complete);

        let events = heard.lock().unwrap();
        let ready = events
            .iter()
            .find(|ev| ev["phase"] == "ready")
            .expect("foreground resume must flush owed non-replacement Ready");
        assert_eq!(ready["affectsCurrentPage"], true);
        assert!(ready["gatewayId"].is_null());
        assert_eq!(ready["replaced"], false);
        assert!(ready["replacementGeneration"].is_null());
        {
            let transport = state.main_transport_state.lock().unwrap();
            let st = transport.as_ref().unwrap();
            assert!(
                !st.pending_ready_clear,
                "delivering Ready(false) must clear pending_ready_clear"
            );
            assert!(st.latest_ready_sequence.is_none());
        }
    }
}
