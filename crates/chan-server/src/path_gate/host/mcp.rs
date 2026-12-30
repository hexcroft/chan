//! The tenant's MCP server factory: what each session of the tenant's MCP
//! bridge ([`crate::mcp_bridge`]) builds its server from.
//!
//! A hosted `chan_llm::mcp::Server` is made of two things, and the factory
//! holds both and hands out neither: the resolver the tools other than
//! `read_file` and `write_file` reach the tenant's workspace through, and
//! the hosted text adapter that answers those two. The bridge holds the
//! factory and the servers it builds, never the resolver or the workspace
//! it resolves.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chan_llm::mcp::{HostedText, Server};
use chan_workspace::Workspace;

use crate::path_gate::hosted_text::HostedAdapter;
use crate::state::AppState;

/// The resolver a hosted server's tools other than `read_file` and
/// `write_file` reach the tenant's workspace through, boxed as `chan_llm`
/// calls it.
type WorkspaceFor =
    dyn Fn() -> Pin<Box<dyn Future<Output = Option<Arc<Workspace>>> + Send>> + Send + Sync;

/// What a session of the tenant's MCP bridge builds its server from
/// ([`Self::build`]): the workspace resolver and the hosted text adapter of
/// one tenant. It has no accessor and is not `Clone`: the bridge takes it
/// through its readiness channel and can only build servers from it.
pub(crate) struct McpServerFactory {
    workspace_for: Arc<WorkspaceFor>,
    text: Arc<dyn HostedText>,
}

impl McpServerFactory {
    /// The factory of the tenant `state` belongs to. Its resolver holds the
    /// tenant's cell and reads it as each tool runs, so an idle session
    /// keeps no workspace; its adapter ([`HostedAdapter`]) holds the state
    /// weakly and answers closed once it is gone. Neither the factory nor a
    /// server built from it keeps the tenant's state alive.
    pub(super) fn for_tenant(state: &Arc<AppState>) -> Self {
        let cell = Arc::clone(&state.workspace.cell);
        Self::over(
            // A tool waits for a cell a reset or an import holds, in async
            // code, before its body takes a thread of the blocking pool.
            move || {
                let cell = Arc::clone(&cell);
                async move {
                    let cell = cell.read().await;
                    let Some(cell) = cell.as_ref() else {
                        tracing::warn!(
                            "mcp bridge cannot snapshot workspace: workspace_cell missing"
                        );
                        return None;
                    };
                    Some(cell.workspace.clone())
                }
            },
            Arc::new(HostedAdapter::new(
                Arc::downgrade(state),
                super::HostedAdapterToken(()),
            )),
        )
    }

    /// A hosted server for one session: `read_file` and `write_file` answer
    /// through the factory's adapter, and the other tools resolve the
    /// workspace through its resolver as they run.
    pub(crate) fn build(&self) -> Server {
        let workspace_for = Arc::clone(&self.workspace_for);
        Server::hosted(move || workspace_for(), Arc::clone(&self.text))
    }

    fn over<F, Resolved>(workspace_for: F, text: Arc<dyn HostedText>) -> Self
    where
        F: Fn() -> Resolved + Send + Sync + 'static,
        Resolved: Future<Output = Option<Arc<Workspace>>> + Send + 'static,
    {
        Self {
            workspace_for: Arc::new(move || Box::pin(workspace_for())),
            text,
        }
    }

    /// A factory over a resolver and an adapter of a test's own.
    #[cfg(test)]
    pub(crate) fn test_over<F, Resolved>(workspace_for: F, text: Arc<dyn HostedText>) -> Self
    where
        F: Fn() -> Resolved + Send + Sync + 'static,
        Resolved: Future<Output = Option<Arc<Workspace>>> + Send + 'static,
    {
        Self::over(workspace_for, text)
    }

    /// A factory over a resolver of a test's own and the adapter of the
    /// tenant whose state `state` is, which answers every call closed where
    /// that state is gone. The bridge's tests over a Unix socket are its
    /// callers.
    #[cfg(all(test, unix))]
    pub(crate) fn test_hosted<F, Resolved>(
        workspace_for: F,
        state: std::sync::Weak<AppState>,
    ) -> Self
    where
        F: Fn() -> Resolved + Send + Sync + 'static,
        Resolved: Future<Output = Option<Arc<Workspace>>> + Send + 'static,
    {
        Self::over(
            workspace_for,
            Arc::new(HostedAdapter::new(state, super::HostedAdapterToken(()))),
        )
    }

    /// A resolver over the cell of the tenant `state` belongs to, as
    /// [`Self::for_tenant`] builds one, for a test to hand
    /// [`Self::test_hosted`]: each call runs `entered`, then waits for the
    /// cell in async code and answers the workspace it holds then.
    #[cfg(all(test, unix))]
    pub(crate) fn test_resolver(
        state: &AppState,
        entered: impl Fn() + Send + Sync + 'static,
    ) -> Box<WorkspaceFor> {
        let cell = Arc::clone(&state.workspace.cell);
        Box::new(move || {
            entered();
            let cell = Arc::clone(&cell);
            Box::pin(async move {
                cell.read()
                    .await
                    .as_ref()
                    .map(|cell| cell.workspace.clone())
            })
        })
    }
}
