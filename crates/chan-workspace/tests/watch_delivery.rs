// What a real disk event delivers to `Workspace::watch`: a legacy user-root
// `.Drafts/` file is ordinary content, a sidecar draft never reaches the
// callback, and a delete and a move-in from outside the root both arrive.
//
// Each test acts, then writes a fence file in the root and collects every
// event the callback receives up to the fence's own. The watcher delivers
// a root's events in order, so what the action produced has arrived by
// then; the budget only bounds a delivery that never comes.

use chan_workspace::{Library, WatchCallback, WatchEvent, WatchKind, Workspace};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BUDGET: Duration = Duration::from_secs(20);
const FENCE: &str = "fence.md";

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

/// Run `act` under a live watch, write the fence, and answer every event
/// the callback received before the fence's own.
fn events_before_fence(
    root: &Path,
    workspace: &Arc<Workspace>,
    act: impl FnOnce(),
) -> Vec<WatchEvent> {
    let (tx, rx) = mpsc::channel();
    let watch = workspace.watch(Arc::new(Events(tx))).unwrap();
    act();
    std::fs::write(root.join(FENCE), b"fence").unwrap();
    let deadline = Instant::now() + BUDGET;
    let mut events = Vec::new();
    loop {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the fence write reaches the watch callback");
        let names_fence = [event.path.as_deref(), event.to.as_deref()].contains(&Some(FENCE));
        if names_fence {
            break;
        }
        events.push(event);
    }
    drop(watch);
    events
}

fn names(event: &WatchEvent, rel: &str) -> bool {
    [event.path.as_deref(), event.to.as_deref()].contains(&Some(rel))
}

#[test]
fn a_legacy_user_root_draft_reaches_the_watch_callback() {
    let (_config, root, workspace) = fixture();
    std::fs::create_dir_all(root.path().join(".Drafts/old")).unwrap();
    let events = events_before_fence(root.path(), &workspace, || {
        std::fs::write(root.path().join(".Drafts/old/note.md"), b"# old note\n").unwrap();
    });
    assert!(
        events
            .iter()
            .any(|event| event.kind != WatchKind::Removed && names(event, ".Drafts/old/note.md")),
        "a file under the root's .Drafts is ordinary user content: {events:?}"
    );
}

#[test]
fn a_sidecar_draft_never_reaches_the_watch_callback() {
    let (_config, root, workspace) = fixture();
    let draft = workspace.create_draft_dir("untitled-1").unwrap();
    let events = events_before_fence(root.path(), &workspace, || {
        std::fs::write(draft.abs.join("draft.md"), b"# new draft\n").unwrap();
    });
    assert!(
        draft.abs.join("draft.md").is_file(),
        "fixture: the draft was written"
    );
    assert!(
        events.iter().all(|event| {
            let named: Vec<&str> = [event.path.as_deref(), event.to.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            !named.is_empty() && !named.iter().any(|path| path.contains("untitled-1"))
        }),
        "no event of a sidecar draft write reaches the callback: {events:?}"
    );
}

#[test]
fn deleting_a_tracked_file_reaches_the_watch_callback() {
    let (_config, root, workspace) = fixture();
    workspace.write_text("doomed.md", "# doomed\n").unwrap();
    let events = events_before_fence(root.path(), &workspace, || {
        std::fs::remove_file(root.path().join("doomed.md")).unwrap();
    });
    assert!(
        events.iter().any(|event| match event.kind {
            WatchKind::Removed => names(event, "doomed.md"),
            // A backend that reports a delete as a move away names it as
            // the source only.
            WatchKind::Renamed => event.path.as_deref() == Some("doomed.md") && event.to.is_none(),
            _ => false,
        }),
        "the delete of a tracked file reaches the callback: {events:?}"
    );
}

#[test]
fn a_file_moved_in_from_outside_the_root_reaches_the_watch_callback() {
    let (_config, root, workspace) = fixture();
    let outside = TempDir::new().unwrap();
    let source = outside.path().join("moved-in.md");
    std::fs::write(&source, b"# moved in\n").unwrap();
    let events = events_before_fence(root.path(), &workspace, || {
        std::fs::rename(&source, root.path().join("moved-in.md")).unwrap();
    });
    assert!(
        events
            .iter()
            .any(|event| event.kind != WatchKind::Removed && names(event, "moved-in.md")),
        "a move-in from an unwatched directory delivers its destination: {events:?}"
    );
}
