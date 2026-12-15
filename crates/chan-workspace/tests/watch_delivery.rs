// What a real disk event delivers to `Workspace::watch`: a legacy user-root
// `.Drafts/` file is ordinary content, a delete and a move-in from outside
// the root both arrive, and a sidecar draft never reaches the callback.
//
// A positive test waits for its own event: a backend can deliver a
// rescan's events in its own order (a kqueue directory rescan reports
// additions before removals, and new entries in hash order), so no later
// write can stand in for it. The budget only bounds a delivery that never
// comes.

use chan_workspace::{Library, WatchCallback, WatchEvent, WatchKind, Workspace};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BUDGET: Duration = Duration::from_secs(20);

struct Events(mpsc::Sender<WatchEvent>);

impl WatchCallback for Events {
    fn on_event(&self, event: WatchEvent) {
        let _ = self.0.send(event);
    }
}

fn fixture() -> (TempDir, TempDir, Arc<Workspace>) {
    let config = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(root.path()).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    (config, root, workspace)
}

fn names(event: &WatchEvent, rel: &str) -> bool {
    [event.path.as_deref(), event.to.as_deref()].contains(&Some(rel))
}

/// Wait for the first event `wanted` accepts, until the budget runs out.
/// Answers that event and the events seen before it, or every event seen
/// on a timeout.
fn wait_for(
    rx: &mpsc::Receiver<WatchEvent>,
    wanted: impl Fn(&WatchEvent) -> bool,
) -> Result<(WatchEvent, Vec<WatchEvent>), Vec<WatchEvent>> {
    let deadline = Instant::now() + BUDGET;
    let mut seen = Vec::new();
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(event) if wanted(&event) => return Ok((event, seen)),
            Ok(event) => seen.push(event),
            Err(_) => return Err(seen),
        }
    }
}

/// A file event: a creation, a change or a rename, never a removal or the
/// backend's own error report.
fn lands(event: &WatchEvent, rel: &str) -> bool {
    matches!(
        event.kind,
        WatchKind::Created | WatchKind::Modified | WatchKind::Renamed
    ) && names(event, rel)
}

#[test]
fn a_legacy_user_root_draft_reaches_the_watch_callback() {
    let (_config, root, workspace) = fixture();
    std::fs::create_dir_all(root.path().join(".Drafts/old")).unwrap();
    let (tx, rx) = mpsc::channel();
    let _watch = workspace.watch(Arc::new(Events(tx))).unwrap();
    std::fs::write(root.path().join(".Drafts/old/note.md"), b"# old note\n").unwrap();
    if let Err(seen) = wait_for(&rx, |event| lands(event, ".Drafts/old/note.md")) {
        panic!("a file under the root's .Drafts is ordinary user content: {seen:?}");
    }
}

#[test]
fn deleting_a_tracked_file_reaches_the_watch_callback() {
    let (_config, root, workspace) = fixture();
    workspace.write_text("doomed.md", "# doomed\n").unwrap();
    let (tx, rx) = mpsc::channel();
    let _watch = workspace.watch(Arc::new(Events(tx))).unwrap();
    std::fs::remove_file(root.path().join("doomed.md")).unwrap();
    let deleted = |event: &WatchEvent| match event.kind {
        WatchKind::Removed => names(event, "doomed.md"),
        // A backend that reports a delete as a move away names it as the
        // source only.
        WatchKind::Renamed => event.path.as_deref() == Some("doomed.md") && event.to.is_none(),
        WatchKind::Created | WatchKind::Modified | WatchKind::ProviderError => false,
    };
    if let Err(seen) = wait_for(&rx, deleted) {
        panic!("the delete of a tracked file reaches the callback: {seen:?}");
    }
}

#[test]
fn a_file_moved_in_from_outside_the_root_reaches_the_watch_callback() {
    let (_config, root, workspace) = fixture();
    let outside = TempDir::new().unwrap();
    let source = outside.path().join("moved-in.md");
    std::fs::write(&source, b"# moved in\n").unwrap();
    let (tx, rx) = mpsc::channel();
    let _watch = workspace.watch(Arc::new(Events(tx))).unwrap();
    std::fs::rename(&source, root.path().join("moved-in.md")).unwrap();
    if let Err(seen) = wait_for(&rx, |event| lands(event, "moved-in.md")) {
        panic!("a move-in from an unwatched directory delivers its destination: {seen:?}");
    }
}

/// Nothing else in the root changes here, so its watch delivers nothing
/// but the fence. The fence write bounds the wait and orders only the
/// root's own watch: this checks what reached the callback by the time
/// the root's fence did.
#[test]
fn a_sidecar_draft_never_reaches_the_watch_callback() {
    const FENCE: &str = "fence.md";
    let (_config, root, workspace) = fixture();
    let draft = workspace.create_draft_dir("untitled-1").unwrap();
    let (tx, rx) = mpsc::channel();
    let _watch = workspace.watch(Arc::new(Events(tx))).unwrap();
    std::fs::write(draft.abs.join("draft.md"), b"# new draft\n").unwrap();
    std::fs::write(root.path().join(FENCE), b"fence").unwrap();
    let (fence, before_fence) = match wait_for(&rx, |event| names(event, FENCE)) {
        Ok(found) => found,
        Err(seen) => panic!("the fence write reaches the callback: {seen:?}"),
    };
    assert!(
        lands(&fence, FENCE),
        "the fence arrives as a file event: {fence:?}"
    );
    assert!(
        draft.abs.join("draft.md").is_file(),
        "fixture: the draft was written"
    );
    assert!(
        before_fence.is_empty(),
        "nothing but the fence reaches the callback after a sidecar draft write: \
         {before_fence:?}"
    );
}
