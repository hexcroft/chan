//! The directory a new terminal starts in. It is resolved here, under the
//! view's pin or through the standalone surface's capability root, and
//! travels to the terminal registry inside a [`SpawnDir`], which only
//! [`SpawnDir::attach`] opens: the physical path never returns to a route.

use std::path::PathBuf;

use chan_workspace::MiniWorkspace;

use super::super::TenantWorkspace;
use super::WorkspaceReadView;
use crate::terminal_sessions::{
    AttachHandle, CreateError, CreateOptions, OutputFlow, Registry, TerminalPlacement,
};

/// A resolved directory for a new terminal to start in. Its path is private
/// to this module and has no accessor.
pub(crate) struct SpawnDir(PathBuf);

/// What a terminal socket asks the registry for beside the directory: the
/// session to attach to, or the options of the one to create.
pub(crate) struct TerminalAttach<'a> {
    /// The session to attach to; `None` creates one.
    pub(crate) id: Option<&'a str>,
    /// The output sequence the client holds of that session.
    pub(crate) since: Option<u64>,
    /// The options of a session to create. Their `cwd` is the directory's
    /// to fill.
    pub(crate) options: CreateOptions,
    /// Where the client lays the session out.
    pub(crate) placement: TerminalPlacement,
    /// The session life the client last showed.
    pub(crate) client_generation: Option<u64>,
    /// How the client reports what it has parsed.
    pub(crate) flow: Option<OutputFlow>,
}

impl TenantWorkspace {
    /// The directory a new terminal of the workspace `view` pins starts in:
    /// `rel` resolved under the pinned root to a real directory, or `None`
    /// for no `rel`, where the registry's default applies. The root must
    /// still exist. A refusal is the text of the 400 the socket answers.
    /// It refuses a view of another tenant, and runs no final check: the
    /// root is the tenant's for as long as the tenant lives. Blocking: it
    /// touches the root.
    pub(crate) fn terminal_spawn_dir(
        &self,
        view: &WorkspaceReadView,
        rel: Option<&str>,
    ) -> Result<Option<SpawnDir>, String> {
        self.own_view(view).map_err(|refusal| refusal.to_string())?;
        resolve_terminal_cwd(&view.pinned, rel).map(|dir| dir.map(SpawnDir))
    }
}

/// The workspace's own read of a terminal's reported directory, with no
/// final check, as the forwards beside the view are.
impl WorkspaceReadView {
    /// The workspace-relative name of a physical path under the root, such
    /// as the directory a terminal reports
    /// ([`Workspace::physical_path_to_virtual`](chan_workspace::Workspace::physical_path_to_virtual)).
    pub(crate) fn physical_path_to_virtual(&self, path: &std::path::Path) -> Option<String> {
        self.pinned.physical_path_to_virtual(path)
    }
}

impl SpawnDir {
    /// The directory a new terminal of the standalone Files surface starts
    /// in: `rel` resolved through `fs`'s capability root, else its canonical
    /// home, so the gesture always lands somewhere. Blocking: it touches the
    /// disk.
    pub(crate) fn standalone(fs: &MiniWorkspace, rel: Option<&str>) -> SpawnDir {
        SpawnDir(resolve_standalone_files_cwd(fs, rel))
    }

    /// Attach to the session `attach` names, or create one that starts in
    /// `dir`, the registry's default directory where it is `None`.
    pub(crate) fn attach(
        dir: Option<SpawnDir>,
        registry: &Registry,
        attach: TerminalAttach<'_>,
    ) -> Result<AttachHandle, CreateError> {
        let TerminalAttach {
            id,
            since,
            mut options,
            placement,
            client_generation,
            flow,
        } = attach;
        options.cwd = dir.map(|SpawnDir(path)| path);
        registry.get_or_create_for_ws(id, since, options, placement, client_generation, flow)
    }
}

#[cfg(test)]
impl SpawnDir {
    /// The directory itself, for a test that compares where a terminal
    /// would start.
    pub(crate) fn test_path(&self) -> &std::path::Path {
        &self.0
    }
}

fn resolve_terminal_cwd(
    workspace: &chan_workspace::Workspace,
    cwd: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    workspace
        .ensure_root_available()
        .map_err(|error| format!("invalid terminal cwd: {error}"))?;
    let Some(raw) = cwd else {
        return Ok(None);
    };
    let rel = raw.trim();
    workspace
        .resolve_physical_dir(rel)
        .map(Some)
        .map_err(|e| format!("invalid terminal cwd: {e}"))
}

/// Resolve a Files-window spawn cwd through the standalone capability
/// root. The wire form is root-relative, so an absolute path is refused
/// by `MiniWorkspace` rather than joined under the root (joining would
/// double-prefix a PTY-reported absolute cwd); every refusal falls back
/// to the canonical home so the gesture stays usable when the requested
/// directory disappeared.
fn resolve_standalone_files_cwd(fs: &chan_workspace::MiniWorkspace, cwd: Option<&str>) -> PathBuf {
    if let Some(raw) = cwd {
        if let Ok(abs) = fs.resolve_directory(raw.trim()) {
            return abs;
        }
    }
    fs.resolve_directory(fs.start_rel())
        .or_else(|_| fs.resolve_directory(""))
        .unwrap_or_else(|_| fs.root().to_path_buf())
}

#[cfg(test)]
mod tests {
    use chan_workspace::Library;
    use tempfile::TempDir;

    use super::*;
    use crate::state::StateAccessError;

    /// A tenant of its own over a fresh workspace with a `notes` directory,
    /// with what keeps the two on disk.
    struct Fixture {
        _config: TempDir,
        root: TempDir,
        tenant: TenantWorkspace,
    }

    fn fixture() -> Fixture {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        std::fs::create_dir(root.path().join("notes")).expect("a directory");
        let tenant = TenantWorkspace::test_over(library, workspace);
        Fixture {
            _config: config,
            root,
            tenant,
        }
    }

    /// Where a resolution said a terminal starts, or its refusal.
    fn told(answer: Result<Option<SpawnDir>, String>) -> String {
        match answer {
            Ok(Some(dir)) => dir.test_path().to_string_lossy().into_owned(),
            Ok(None) => "none".into(),
            Err(refusal) => format!("refused: {refusal}"),
        }
    }

    /// A tenant resolves a terminal's directory through its own view, and
    /// through that view still once the gate began a new generation, since
    /// the root is the tenant's for life; another tenant's view, current for
    /// its own tenant, is refused as one that is not current.
    #[test]
    fn a_spawn_dir_is_resolved_through_the_tenants_own_view_only() {
        let (ours, theirs) = (fixture(), fixture());
        let notes = ours
            .root
            .path()
            .canonicalize()
            .expect("canonical root")
            .join("notes");
        let own = ours.tenant.read_view().expect("a filled cell");
        let fresh = told(ours.tenant.terminal_spawn_dir(&own, Some("notes")));
        ours.tenant.gate.test_advance_generation();
        let later = told(ours.tenant.terminal_spawn_dir(&own, Some("notes")));
        let foreign = told(ours.tenant.terminal_spawn_dir(
            &theirs.tenant.read_view().expect("a filled cell"),
            Some("notes"),
        ));
        let notes = notes.to_string_lossy().into_owned();
        assert_eq!(
            (fresh, later, foreign),
            (
                notes.clone(),
                notes,
                format!("refused: {}", StateAccessError::Busy)
            ),
            "(our view, our view once the gate began a new generation, their view)"
        );
    }

    /// An attach that creates a session starts it in the directory it was
    /// given, not in the registry's default.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_attach_starts_a_new_terminal_in_its_spawn_dir() {
        use crate::terminal_sessions::{CloseReason, ControlSocketEnv, RegistryConfig};

        let tmp = TempDir::new().expect("registry root");
        let root = tmp.path().canonicalize().expect("canonical root");
        let work = root.join("work");
        std::fs::create_dir(&work).expect("a directory");
        let registry = Registry::new(RegistryConfig {
            workspace_root: root.clone(),
            mcp_socket_path: None,
            control_socket: ControlSocketEnv::None,
            terminal: crate::config::TerminalConfig::default(),
        });
        let handle = SpawnDir::attach(
            Some(SpawnDir(work.clone())),
            &registry,
            TerminalAttach {
                id: None,
                since: None,
                options: CreateOptions {
                    size: portable_pty::PtySize {
                        cols: 80,
                        rows: 24,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: None,
                    tab_group: None,
                    window_id: None,
                    mcp_env: false,
                    cwd: None,
                    command: Some("sleep 5".into()),
                    env: Default::default(),
                    profile: None,
                },
                placement: TerminalPlacement::default(),
                client_generation: None,
                flow: None,
            },
        )
        .expect("a new terminal");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut started = handle.cwd();
        while started.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            started = handle.cwd();
        }
        registry.close_all(CloseReason::Shutdown);
        drop(handle);
        assert_eq!(
            started.and_then(|dir| dir.canonicalize().ok()),
            Some(work),
            "the directory the new terminal started in"
        );
    }
}
