//! What the control socket and the routes may do with the scope a tenant is
//! served in.
//!
//! The scope ([`UnserveScope`]) is the host that mounted the tenant, a
//! standalone serve whose one workspace it is, or neither. The socket never
//! holds it. It holds two projections of it, each taken from its control
//! adapter ([`ControlAdapter`](super::ControlAdapter)): a [`CloseHandle`],
//! which closes whatever the process serves for a path, and a
//! [`WindowHost`], the host's window, membership and tunnel calls. A route
//! is given one answer of the host's at a time, whether it lists a window
//! as one of the tenant's ([`TenantWorkspace::managed_window_membership`]),
//! and neither the scope nor the host.

use std::path::Path;
use std::sync::Arc;

use chan_library::{HostControl, UnserveScope};
use chan_shell::ControlResponse;

use crate::path_gate::{MembershipUnavailable, TenantWorkspace};
use crate::{
    DiscardPolicy, DiscardWindowOutcome, ExpectedControlTenant, ReapControlWindowOutcome,
    ResolvedWindowTarget, WindowRecord,
};

/// The close of whatever a process serves for a path, the server side of
/// `chan close`. It holds the scope its tenant is served in and nothing
/// else of the tenant, so a close that unmounts the tenant it was asked
/// through keeps neither the tenant's cell nor its workspace alive.
#[derive(Clone)]
pub(crate) struct CloseHandle {
    pub(super) scope: UnserveScope,
}

/// Builds the JSON refusal body the `chan` CLI parses for the live-terminal
/// count.
fn live_terminals_body(active_terminals: usize) -> String {
    format!(r#"{{"error":"live_terminals","active_terminals":{active_terminals}}}"#)
}

/// How long the control socket waits for a host's close or removal of a
/// workspace before it answers that the workspace is still releasing: as
/// long as the desktop handoff waits for a removal, the tenant tasks' grace,
/// the teardown's release wait and the two hops the host bounds that may
/// ask the workspace's filesystem, the hold on the editors and the
/// unregister, with three seconds for the rest. A close or a removal whose
/// hops each answer within their own bounds answers with its own outcome.
pub(crate) const HOST_UNSERVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
    chan_library::tenant::TENANT_TASK_SHUTDOWN_GRACE.as_secs()
        + chan_library::host::WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT.as_secs()
        + 2 * chan_library::host::REMOVAL_HOP_TIMEOUT.as_secs()
        + 3,
);

#[cfg(test)]
tokio::task_local! {
    pub(crate) static HOST_UNSERVE_TEST_BOUND: std::time::Duration;
}

/// A test can shorten one control-socket host call without shortening other
/// calls running in the same process.
#[cfg(test)]
pub(crate) fn host_unserve_bound() -> std::time::Duration {
    HOST_UNSERVE_TEST_BOUND
        .try_with(|bound| *bound)
        .unwrap_or(HOST_UNSERVE_TIMEOUT)
}

#[cfg(not(test))]
fn host_unserve_bound() -> std::time::Duration {
    HOST_UNSERVE_TIMEOUT
}

impl CloseHandle {
    /// Tear down whatever this process serves for `path`, the server side of
    /// `chan close`. The scope (built at mount time) decides: a standalone
    /// `chan serve` serve of that root fires its graceful-shutdown signal so the
    /// process exits and the flock releases; a multi-tenant host unmounts just
    /// that tenant; an opt-out process refuses. The response still flushes before
    /// a standalone process drains and exits.
    ///
    /// `remove` carries `chan workspace forget` through to a HOST: it then also
    /// UNREGISTERS the workspace from its library + overlay (so a devserver-served
    /// workspace disappears from the launcher and does not survive a restart), not
    /// just unmounts it. The host's removal refuses, keeping the registration,
    /// while the workspace's editor recovery store holds a record or its drafts a
    /// draft that holds text, unless `unsaved` discards that text; the answer
    /// names the store, what it holds and the discard. A mounted workspace's
    /// removal refuses before it lets the workspace go, so a CLI one release
    /// behind, which deletes the workspace's metadata itself after a refusal once
    /// the writer lock is free, finds the lock held and stops.
    /// Before either closes anything, the editors' hold refuses while a session's
    /// text reached neither its file nor its record. A standalone serve holds its
    /// editors the same way, refusing over such text unless a forget discards it,
    /// keeps the hold to its exit, and otherwise exits; the caller forgets the
    /// local registry.
    ///
    /// A host call has fifteen seconds to answer. At that bound the host future
    /// is dropped, releasing any root lock it holds, and the client receives
    /// the same retry answer as a still-releasing workspace. Key resolution, a
    /// blocking lookup or unregister, and a mounted close's teardown hop already
    /// started by the host can finish after that answer.
    pub(crate) async fn unserve(
        &self,
        path: &Path,
        remove: bool,
        unsaved: chan_workspace::UnsavedText,
    ) -> ControlResponse {
        match &self.scope {
            UnserveScope::Standalone {
                root,
                shutdown_tx,
                editors,
            } => {
                if !same_path(root, path) {
                    return ControlResponse::Error {
                        message: format!(
                            "this server does not serve {} (it serves {})",
                            path.display(),
                            root.display()
                        ),
                    };
                }
                let doing = if remove { "removing" } else { "unmounting" };
                // The editors are held as a host's close holds them, and the hold
                // is kept to the process's exit, so the shutdown's own close finds
                // every session as this look left it. Only a forget that
                // discards the unsaved text goes ahead over text that reached
                // neither its file nor its record.
                if let Some(cell) = editors.cell() {
                    let still_writing = || ControlResponse::Error {
                        message: format!(
                            "{doing} {}: {}",
                            path.display(),
                            chan_library::Error::EditorsStillWriting
                        ),
                    };
                    // Another close's hold in flight answers at once.
                    let Some(hold) = cell.hold_editors() else {
                        return still_writing();
                    };
                    // The hold runs as a task of its own, so one that outlives
                    // the bound still ends, letting its freeze and claim go.
                    let held = tokio::time::timeout(
                        chan_library::host::REMOVAL_HOP_TIMEOUT,
                        tokio::spawn(hold),
                    )
                    .await;
                    let (hold, unrecorded) = match held {
                        Ok(Ok(Ok(held))) => held,
                        Ok(Ok(Err(error))) => {
                            return ControlResponse::Error {
                                message: format!("{doing} {}: {error}", path.display()),
                            }
                        }
                        Ok(Err(error)) => {
                            return ControlResponse::Error {
                                message: format!("{doing} {}: {error}", path.display()),
                            }
                        }
                        Err(_) => return still_writing(),
                    };
                    let discards =
                        remove && matches!(unsaved, chan_workspace::UnsavedText::Discard);
                    if !unrecorded.is_empty() && !discards {
                        return ControlResponse::Error {
                            message: format!(
                                "{doing} {}: {}",
                                path.display(),
                                crate::routes::unwritten_text_sentence(
                                    &chan_library::Error::UnwrittenText { paths: unrecorded },
                                    Some(path)
                                )
                            ),
                        };
                    }
                    editors.keep(hold);
                }
                // The serve exits because its workspace is closed: its pages'
                // live editing ends.
                editors.stop().close();
                let _ = shutdown_tx.send(true);
                ControlResponse::Ok {
                    message: format!("unserving {}", path.display()),
                }
            }
            UnserveScope::Host(weak) => match weak.upgrade() {
                None => ControlResponse::Error {
                    message: "host is shutting down".into(),
                },
                // `--remove` routes through the host's registry+overlay removal (the
                // `DELETE /api/library/workspaces/{id}` equivalent), so the host's
                // own library + persisted overlay reflect it; a plain close just
                // unmounts the tenant and keeps the registration.
                Some(host) => {
                    let (outcome, done, held, doing) = if remove {
                        let outcome = tokio::time::timeout(
                            host_unserve_bound(),
                            host.remove_workspace_for_root(path, false, unsaved),
                        )
                        .await;
                        (outcome, "removed", "registered", "removing")
                    } else {
                        let outcome = tokio::time::timeout(
                            host_unserve_bound(),
                            host.close_workspace_for_root(path, false),
                        )
                        .await;
                        (outcome, "unmounted", "mounted", "unmounting")
                    };
                    match outcome {
                        Ok(Ok(chan_library::WorkspaceLifecycleOutcome::Completed)) => {
                            ControlResponse::Ok {
                                message: format!("{done} {}", path.display()),
                            }
                        }
                        Ok(Ok(chan_library::WorkspaceLifecycleOutcome::NotFound)) => {
                            ControlResponse::Error {
                                message: format!("no workspace {held} for {}", path.display()),
                            }
                        }
                        Ok(Ok(chan_library::WorkspaceLifecycleOutcome::Refused {
                            active_terminals,
                        })) => ControlResponse::Error {
                            message: live_terminals_body(active_terminals),
                        },
                        // An earlier call still holds the root, this close's own
                        // teardown is held, or this handler's bound expired.
                        Ok(Err(chan_library::Error::Core(
                            chan_workspace::ChanError::WorkspaceAlreadyOpen,
                        )))
                        | Err(_) => ControlResponse::Error {
                            message: format!(
                                "{doing} {}: {}",
                                path.display(),
                                chan_library::WORKSPACE_STILL_RELEASING
                            ),
                        },
                        // The removal's wipe refused over the recovery store or
                        // the drafts.
                        Ok(Err(chan_library::Error::Core(
                            error @ chan_workspace::ChanError::UnsavedRecoveryText { .. },
                        ))) => ControlResponse::Error {
                            message: format!(
                                "{doing} {}: {}",
                                path.display(),
                                crate::routes::held_records_sentence(&error, &[], Some(path))
                            ),
                        },
                        // The hold refused over text in neither its file nor
                        // its record.
                        Ok(Err(error @ chan_library::Error::UnwrittenText { .. })) => {
                            ControlResponse::Error {
                                message: format!(
                                    "{doing} {}: {}",
                                    path.display(),
                                    crate::routes::unwritten_text_sentence(&error, Some(path))
                                ),
                            }
                        }
                        Ok(Err(e)) => ControlResponse::Error {
                            message: format!("{doing} {}: {e}", path.display()),
                        },
                    }
                }
            },
            UnserveScope::Unsupported => ControlResponse::Error {
                message: format!(
                    "cannot unserve {} from here: this process exposes no control-socket teardown",
                    path.display()
                ),
            },
        }
    }
}

/// Whether two paths denote the same workspace root, comparing canonical
/// forms and falling back to the literal path when the filesystem can't
/// canonicalize (a root that moved or went missing still matches itself).
fn same_path(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

/// [`CloseHandle::unserve`] over a bare scope, for a test that holds a
/// scope and no tenant.
#[cfg(test)]
pub(crate) async fn handle_unserve(
    scope: &UnserveScope,
    path: &Path,
    remove: bool,
    unsaved: chan_workspace::UnsavedText,
) -> ControlResponse {
    CloseHandle {
        scope: scope.clone(),
    }
    .unserve(path, remove, unsaved)
    .await
}

/// A tenant's host as the control socket may use it: its window set, its
/// membership and its tunnels, each call a forward of the host's own
/// ([`HostControl`]). It is the host upgraded once, for a command that asks
/// it several things and passes it to its helpers. Nothing hands the host
/// itself out, and its close and removal of a workspace and its open of a
/// path outside one are not among the forwards.
pub(crate) struct WindowHost(pub(super) Arc<dyn HostControl>);

impl WindowHost {
    /// [`HostControl::assemble_window_records`].
    pub(crate) fn assemble_window_records(&self) -> Vec<WindowRecord> {
        self.0.assemble_window_records()
    }

    /// [`HostControl::resolve_window_target`].
    pub(crate) fn resolve_window_target(
        &self,
        id: &str,
    ) -> Result<Option<ResolvedWindowTarget>, chan_library::Error> {
        self.0.resolve_window_target(id)
    }

    /// [`HostControl::control_tenant_prefix`].
    pub(crate) fn control_tenant_prefix(&self, window_id: &str) -> Option<String> {
        self.0.control_tenant_prefix(window_id)
    }

    /// [`HostControl::live_terminal_count`].
    pub(crate) fn live_terminal_count(&self, window_id: &str) -> usize {
        self.0.live_terminal_count(window_id)
    }

    /// [`HostControl::discard_window_with_policy`].
    pub(crate) fn discard_window_with_policy(
        &self,
        window_id: &str,
        policy: DiscardPolicy,
    ) -> Result<DiscardWindowOutcome, chan_library::Error> {
        self.0.discard_window_with_policy(window_id, policy)
    }

    /// [`HostControl::reap_control_window_with_policy`].
    pub(crate) async fn reap_control_window_with_policy(
        &self,
        window_id: &str,
        expected: ExpectedControlTenant,
        policy: DiscardPolicy,
    ) -> Result<ReapControlWindowOutcome, chan_library::Error> {
        self.0
            .reap_control_window_with_policy(window_id, expected, policy)
            .await
    }

    /// [`HostControl::hosts_tunnels`].
    pub(crate) fn hosts_tunnels(&self) -> bool {
        self.0.hosts_tunnels()
    }

    /// [`HostControl::tunnel_registry`].
    pub(crate) fn tunnel_registry(&self) -> Arc<chan_revtunnel::server::TunnelRegistry> {
        self.0.tunnel_registry()
    }
}

impl TenantWorkspace {
    /// Whether the host that serves the tenant lists `window_id` as a
    /// window of `library_id` on the tenant mounted at `tenant_prefix`: what
    /// a managed page's layout write and event attach are held to.
    ///
    /// [`MembershipUnavailable`] where there is no host to ask, the tenant
    /// being served standalone or by a host that is gone, and where the
    /// host could not read its windows.
    pub(crate) fn managed_window_membership(
        &self,
        library_id: &str,
        tenant_prefix: &str,
        window_id: &str,
    ) -> Result<bool, MembershipUnavailable> {
        let chan_library::UnserveScope::Host(host) = &self.scope else {
            return Err(MembershipUnavailable);
        };
        let host = host.upgrade().ok_or(MembershipUnavailable)?;
        host.managed_window_exists(library_id, tenant_prefix, window_id)
            .map_err(|error| {
                tracing::warn!(%error, "checking managed window membership");
                MembershipUnavailable
            })
    }
}
