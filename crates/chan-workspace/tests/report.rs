// Report integration: scoped snapshots, JSONL persistence, and
// incremental updates through the watcher. Uses an isolated
// config dir so the test never touches the developer's real
// ~/.chan; the per-workspace state path is keyed off the tempdir
// root, so multiple test runs don't collide.

// Arc/Mutex/Duration/Instant/WatchCallback/WatchEvent are consumed
// only by the `#[cfg(unix)]`-gated watcher_keeps_report_current
// test + its helpers below (known Windows watcher → ReportFanOut
// delivery gap). Gate the imports on the same predicate so Windows
// clippy doesn't flag them as `unused_imports`.
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

use std::fs;
use std::path::Path;

#[cfg(unix)]
use chan_workspace::watch::{WatchCallback, WatchEvent, WatchKind};
use chan_workspace::{Library, ReportScope};
use tempfile::TempDir;

fn put(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

// Test helpers below are consumed only by watcher_keeps_report_current,
// which is `#[cfg(unix)]`-gated
// (Windows watcher → ReportFanOut delivery gap). Gate the helpers
// on the same predicate so Windows clippy doesn't flag them as
// `dead_code`. Revert this gate when the underlying Windows fanout
// is fixed + the test goes cross-platform again.
#[cfg(unix)]
struct Collector(Mutex<Vec<WatchEvent>>);

#[cfg(unix)]
impl Collector {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Vec::new())))
    }

    /// Whether an event that lands `path` under `root` has arrived: its
    /// creation or modification, or a rename onto it. An atomic write is a
    /// rename, and macOS FSEvents reports it unpaired, naming one path and
    /// no destination; that path is where the rename landed when the file
    /// is there now.
    fn saw(&self, root: &Path, path: &str) -> bool {
        self.0.lock().unwrap().iter().any(|ev| match ev.kind {
            WatchKind::Created | WatchKind::Modified => ev.path.as_deref() == Some(path),
            WatchKind::Renamed => match (ev.path.as_deref(), ev.to.as_deref()) {
                (_, Some(to)) => to == path,
                (Some(only), None) => only == path && root.join(path).is_file(),
                (None, None) => false,
            },
            WatchKind::Removed | WatchKind::ProviderError => false,
        })
    }
}

/// Whether the report persisted at `jsonl` holds a file row for `path`.
/// A cache not written yet holds none.
#[cfg(unix)]
fn persisted_has(jsonl: &Path, path: &str) -> bool {
    let Ok(text) = fs::read_to_string(jsonl) else {
        return false;
    };
    text.lines().any(|line| {
        let row: serde_json::Value = serde_json::from_str(line).expect("a JSONL report row");
        row["kind"] == "file" && row["path"] == path
    })
}

#[cfg(unix)]
impl WatchCallback for Collector {
    fn on_event(&self, ev: WatchEvent) {
        self.0.lock().unwrap().push(ev);
    }
}

#[cfg(unix)]
fn wait_for<F: Fn() -> bool>(predicate: F, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn report_initial_scan_picks_up_markdown_and_code() {
    let cfg = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
    lib.register_workspace(workspace_root.path()).unwrap();
    put(
        workspace_root.path(),
        "notes/today.md",
        "# today\n\nbody.\n",
    );
    put(
        workspace_root.path(),
        "src/lib.rs",
        "fn main() { if true { } }\n",
    );

    let workspace = lib.open_workspace(workspace_root.path()).unwrap();
    let report = workspace.report().unwrap();
    assert!(report.totals.files >= 2);
    let langs: Vec<_> = report.by_language.iter().map(|l| l.name.clone()).collect();
    assert!(langs.iter().any(|n| n == "Rust"));
    assert!(langs.iter().any(|n| n == "Markdown"));
}

#[test]
fn report_for_prefix_restricts_to_subtree() {
    let cfg = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
    lib.register_workspace(workspace_root.path()).unwrap();
    put(workspace_root.path(), "src/a.rs", "fn a() {}\n");
    put(workspace_root.path(), "src/b.rs", "fn b() {}\n");
    put(workspace_root.path(), "README.md", "# x\n");

    let workspace = lib.open_workspace(workspace_root.path()).unwrap();
    let scoped = workspace.report_for_prefix("src").unwrap();
    assert_eq!(scoped.totals.files, 2);
    assert!(scoped.files.iter().all(|f| f.path.starts_with("src/")));
}

// Gated on Unix because the watcher
// → ReportFanOut → report-writer chain doesn't deliver fresh
// file events to workspace.report() on Windows within 5s of polling
// (verified empirically on Windows CI). Known Windows limitation:
// the notify-crate / report-writer event chain on Windows still
// needs root-causing. The wait_for poll body below stays for when
// that fix lands; revert this gate then.
#[cfg(unix)]
#[test]
fn watcher_keeps_report_current() {
    let cfg = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
    lib.register_workspace(workspace_root.path()).unwrap();
    let workspace = lib.open_workspace(workspace_root.path()).unwrap();

    workspace.write_text("a.md", "# a\n").unwrap();

    let collector = Collector::new();
    let cb: Arc<dyn WatchCallback> = collector.clone();
    let _handle = workspace.watch(cb).unwrap();

    // watch() does not warm the report (the content scan is kept off the
    // watcher-registration path), so warm it explicitly here to give the
    // fan-out a live report cell to forward incremental events into. This
    // mirrors the server warming lazily on the first report query. Without it,
    // the b.md event below is a no-op for the report and only a fresh scan
    // would reflect it.
    let _ = workspace.report().unwrap();

    // The warm report persists its first snapshot, without b.md, once the
    // writer's debounce has passed. The check below then reads a cache that
    // existed on disk before the new file did.
    let path = workspace.report_jsonl_path().unwrap();
    assert!(
        wait_for(|| persisted_has(&path, "a.md"), Duration::from_secs(5)),
        "the warm report was never persisted: {}",
        path.display()
    );
    assert!(
        !persisted_has(&path, "b.md"),
        "fixture: the first persisted report predates b.md"
    );

    workspace.write_text("b.md", "# b\n").unwrap();
    assert!(
        wait_for(
            || collector.saw(workspace_root.path(), "b.md"),
            Duration::from_secs(5)
        ),
        "watcher did not report the new file"
    );
    // The fan-out applies an event to the warm report before it calls the
    // watcher's callback, so the report holds b.md once its event arrives.
    assert!(
        workspace
            .report()
            .unwrap()
            .files
            .iter()
            .any(|f| f.path == "b.md"),
        "the report holds b.md when its event arrives"
    );

    // The writer persists the change after its debounce (500 ms in
    // chan-workspace/src/report.rs), replacing the older snapshot.
    assert!(
        wait_for(|| persisted_has(&path, "b.md"), Duration::from_secs(5)),
        "the persisted report never gained b.md: {}",
        path.display()
    );
}

#[test]
fn report_returns_for_empty_workspace() {
    let cfg = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
    lib.register_workspace(workspace_root.path()).unwrap();
    let workspace = lib.open_workspace(workspace_root.path()).unwrap();

    let r = workspace.report().unwrap();
    assert_eq!(r.totals.files, 0);
    assert!(r.by_language.is_empty());
    assert_eq!(r.cocomo.effort_person_months, 0.0);

    // ReportScope::All on an empty workspace returns the same shape.
    let r2 = workspace.report().unwrap();
    assert_eq!(r2.totals.files, r.totals.files);
    let _ = ReportScope::All; // public re-export still exists
}
