//! Owned maintenance: reads that build or warm derived state the workspace
//! owns, its code report and the scan behind it, and the look at its root
//! that a listing takes before it trusts an empty directory. They run here,
//! on the tenant with a view as their argument, and never as a view method,
//! so the names the workspace gives that work stay inside the path gate.
//! Each runs on the view's own workspace and indexer and checks the view: a
//! report or a root once it is read, a preparation before it asks for a
//! scan.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chan_workspace::{ChanError, Report};

use super::super::TenantWorkspace;
use super::{ReadRefused, WorkspaceReadView};
use crate::state::StateAccessError;

/// The part of the workspace's code report a maintained read rolls up.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ReportScope<'a> {
    /// Every file the report counts.
    Whole,
    /// The files whose workspace-relative path starts with the string.
    Prefix(&'a str),
    /// The files at or under the directory, from the report's maintained
    /// per-directory roll-up.
    Dir(&'a str),
    /// The files named, those the report does not count left out.
    Files(&'a [String]),
}

impl TenantWorkspace {
    /// The code report of the workspace `view` pins over `scope`. A cold
    /// report, or one kept under an older scope, is scanned first, and that
    /// scan stops once `cancel` is set. `None` only for a directory with no
    /// counted file at or under it. It refuses a view of another tenant, and
    /// runs the view's final check once the report is read. Blocking.
    pub(crate) fn maintained_report(
        &self,
        view: &WorkspaceReadView,
        scope: ReportScope<'_>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Report>, ReadRefused<ChanError>> {
        self.own_view(view).map_err(ReadRefused::Stale)?;
        let workspace = &view.pinned;
        let outcome = match scope {
            ReportScope::Whole => workspace.report_cancelable(cancel).map(Some),
            ReportScope::Prefix(prefix) => workspace
                .report_for_prefix_cancelable(prefix, cancel)
                .map(Some),
            ReportScope::Dir(dir) => workspace.report_for_dir(dir),
            ReportScope::Files(paths) => workspace
                .report_for_files_cancelable(paths, cancel)
                .map(Some),
        };
        view.settle(outcome)
    }

    /// Whether the root of the workspace `view` pins still stands as the
    /// directory the workspace opened. An open handle can outlive a root
    /// that was removed and read back as an empty directory; this looks at
    /// the live path and answers a missing root as such. It refuses a view
    /// of another tenant, and runs the view's final check after it looks.
    pub(crate) fn live_root(&self, view: &WorkspaceReadView) -> Result<(), ReadRefused<ChanError>> {
        self.own_view(view).map_err(ReadRefused::Stale)?;
        let outcome = view.pinned.ensure_root_available();
        view.settle(outcome)
    }

    /// Ask the view's indexer to prepare the code report of the view's
    /// workspace, a failed scan again when `retry` is set, and answer the
    /// preparation's phase. The view is checked before the indexer is
    /// asked, so a view that is no longer current starts no scan of a
    /// workspace the cell has let go. It refuses a view of another tenant.
    pub(crate) fn prepare_reports(
        &self,
        view: &WorkspaceReadView,
        retry: bool,
    ) -> Result<&'static str, StateAccessError> {
        self.own_view(view)?;
        view.still_current()?;
        Ok(view
            .indexer
            .reports
            .prepare(Arc::clone(&view.pinned), retry))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chan_workspace::{Library, Workspace};
    use tempfile::TempDir;

    use super::*;

    /// A tenant of its own over a fresh workspace with one counted file,
    /// with what keeps the two on disk.
    struct Fixture {
        _config: TempDir,
        _root: TempDir,
        workspace: Arc<Workspace>,
        tenant: TenantWorkspace,
    }

    fn fixture() -> Fixture {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        workspace
            .write_text("src/lib.rs", "fn f() {}\n")
            .expect("a counted file");
        let tenant = TenantWorkspace::test_over(library, Arc::clone(&workspace));
        Fixture {
            _config: config,
            _root: root,
            workspace,
            tenant,
        }
    }

    /// What a preparation answered: its phase, or the check's refusal.
    fn phase(answer: Result<&'static str, StateAccessError>) -> &'static str {
        match answer {
            Ok(phase) => phase,
            Err(StateAccessError::Busy) => "busy",
            Err(StateAccessError::Missing) => "missing",
            Err(StateAccessError::Reopening) => "reopening",
        }
    }

    /// What a maintained report answered: whether it had a report, or the
    /// check's refusal, or its own failure.
    fn told(answer: Result<Option<Report>, ReadRefused<ChanError>>) -> String {
        match answer {
            Ok(Some(_)) => "report".into(),
            Ok(None) => "none".into(),
            Err(ReadRefused::Stale(error)) => phase(Err(error)).into(),
            Err(ReadRefused::Failed(error)) => format!("failed: {error}"),
        }
    }

    /// Every scope of a maintained report answers as the final check does on
    /// a view of a generation the gate has left, though the cell still holds
    /// the workspace it read, and on a view of another tenant; the same
    /// scopes answer on the view before that and on a view taken after.
    #[test]
    fn a_maintained_report_of_a_view_that_is_not_current_answers_as_the_check() {
        let (ours, theirs) = (fixture(), fixture());
        let files = ["src/lib.rs".to_string()];
        let answers = |tenant: &TenantWorkspace, view: &WorkspaceReadView| {
            [
                told(tenant.maintained_report(view, ReportScope::Whole, None)),
                told(tenant.maintained_report(view, ReportScope::Prefix("src/"), None)),
                told(tenant.maintained_report(view, ReportScope::Dir("src"), None)),
                told(tenant.maintained_report(view, ReportScope::Files(&files), None)),
            ]
        };
        let report = || -> [String; 4] { std::array::from_fn(|_| "report".to_string()) };
        let busy = || -> [String; 4] { std::array::from_fn(|_| "busy".to_string()) };
        let kept = ours.tenant.read_view().expect("a filled cell");
        let before = answers(&ours.tenant, &kept);
        ours.tenant.gate.test_advance_generation();
        let stale = answers(&ours.tenant, &kept);
        let fresh = answers(
            &ours.tenant,
            &ours.tenant.read_view().expect("a filled cell"),
        );
        let foreign = answers(
            &ours.tenant,
            &theirs.tenant.read_view().expect("a filled cell"),
        );
        assert_eq!(
            (before, stale, fresh, foreign),
            (report(), busy(), report(), busy()),
            "[whole, prefix, dir, files] on (the view in its generation, the same view once the \
             gate left it, a view taken after, a view of another tenant)"
        );
    }

    /// What a root check answered: that the root stands, that it is gone,
    /// or the final check's refusal.
    fn told_root(answer: Result<(), ReadRefused<ChanError>>) -> String {
        match answer {
            Ok(()) => "stands".into(),
            Err(ReadRefused::Stale(error)) => phase(Err(error)).into(),
            Err(ReadRefused::Failed(ChanError::WorkspaceRootMissing(_))) => "root gone".into(),
            Err(ReadRefused::Failed(error)) => format!("failed: {error}"),
        }
    }

    /// A root check answers as the final check does on a view of a
    /// generation the gate has left, whether the root stands or is gone,
    /// and on a view of another tenant; on a current view it answers the
    /// root as it is, gone once it was removed.
    #[test]
    fn a_root_check_through_a_view_that_is_not_current_answers_as_the_check() {
        let (ours, theirs) = (fixture(), fixture());
        let answer = |view: &WorkspaceReadView| told_root(ours.tenant.live_root(view));
        let kept = ours.tenant.read_view().expect("a filled cell");
        let before = answer(&kept);
        let foreign = answer(&theirs.tenant.read_view().expect("a filled cell"));
        ours.tenant.gate.test_advance_generation();
        let stale = answer(&kept);
        let fresh = ours.tenant.read_view().expect("a filled cell");
        let standing = answer(&fresh);
        std::fs::remove_dir_all(ours.workspace.root()).expect("remove the root");
        let (gone, gone_stale) = (answer(&fresh), answer(&kept));
        assert_eq!(
            [before, foreign, stale, standing, gone, gone_stale],
            ["stands", "busy", "busy", "stands", "root gone", "busy"],
            "[the view in its generation, a view of another tenant, the same view once the gate \
             left it, a view taken after; once the root is removed: the view taken after, the \
             view the gate left]"
        );
    }

    /// A preparation through a view that is no longer current, or through
    /// another tenant's view, answers as the check does and asks for no
    /// scan: the indexer's last scan failed, and an asked scan would clear
    /// that failure and run, where a status poll afterwards still reads it.
    /// A retry through a current view does start the scan.
    #[tokio::test]
    async fn a_preparation_through_a_view_that_is_not_current_starts_no_scan() {
        let (ours, theirs) = (fixture(), fixture());
        let first = ours.tenant.read_view().expect("a filled cell");
        // A scan asked for a workspace whose reports go off before it runs
        // fails, and the failure stays until a retry or a toggle clears it.
        assert_eq!(
            phase(ours.tenant.prepare_reports(&first, false)),
            "building"
        );
        ours.workspace
            .set_reports_enabled(false)
            .expect("reports off");
        let failed = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let answer = phase(ours.tenant.prepare_reports(&first, false));
                if answer != "building" {
                    break answer;
                }
            }
        })
        .await
        .expect("the scan ended");
        ours.workspace
            .set_reports_enabled(true)
            .expect("reports on");
        ours.tenant.gate.test_advance_generation();
        let stale = phase(ours.tenant.prepare_reports(&first, true));
        let foreign = phase(
            ours.tenant
                .prepare_reports(&theirs.tenant.read_view().expect("a filled cell"), true),
        );
        let fresh = ours.tenant.read_view().expect("a filled cell");
        let poll = phase(ours.tenant.prepare_reports(&fresh, false));
        let retry = phase(ours.tenant.prepare_reports(&fresh, true));
        assert_eq!(
            (failed, stale, foreign, poll, retry),
            ("failed", "busy", "busy", "failed", "building"),
            "(the scan of a workspace whose reports went off, a retry through the view once the \
             gate left it, a retry through another tenant's view, a poll through a view taken \
             after, a retry through it)"
        );
    }
}
