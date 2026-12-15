// Import orchestrator. The pure parser + emitter + slug live in
// sibling modules; this one wires them together with a `Workspace`.
//
// Flow:
//   1. Ensure the destination directory exists (create_dir_all).
//   2. Stamp `imported_at` once per batch so all files in the run
//      share a timestamp (useful when grepping later).
//   3. Pre-seed the collision set with the destination's existing
//      file names so we don't pick a path that already exists. The
//      caller's `overwrite` flag controls whether we'd then replace
//      such a file or skip it.
//   4. For each contact, derive the path, write or skip per opts,
//      and record the outcome. A file absent at the look is created
//      exclusively whatever `overwrite` says: one another program puts
//      at the name between the look and the create is kept and the
//      contact is skipped, since the user never chose to replace it.
//
// Errors from the per-file write are captured per-contact rather
// than aborting the whole batch; one weird name shouldn't cost the
// user 200 imports. The orchestrator only returns `Err` for setup
// failures (the destination dir can't be created, etc).

use chrono::Utc;

use crate::error::{ChanError, Result};
use crate::workspace::Workspace;

use super::emit::{render_markdown, EmitContext};
use super::slug::SlugAllocator;
use super::{Contact, ImportOpts, ImportOutcome, ImportSummary};

pub fn run(
    workspace: &Workspace,
    dir: &str,
    contacts: Vec<Contact>,
    opts: ImportOpts,
    progress: &dyn crate::progress::ProgressCallback,
) -> Result<ImportSummary> {
    use crate::progress::{ProgressEvent, ProgressStage};
    let dir = dir.trim_matches('/').to_string();
    if !dir.is_empty() {
        workspace.create_dir(&dir)?;
    }

    let ctx = EmitContext {
        imported_at: Utc::now(),
    };

    let mut summary = ImportSummary::default();
    // Natural-slug picks deliberately land on existing files so the
    // skip/overwrite decision below applies to the exact name; see
    // SlugAllocator's doc for the no-pre-seed rationale.
    let on_disk = |p: &str| workspace.exists(p);
    let mut slugs = SlugAllocator::new(&dir, &on_disk);

    let total = contacts.len() as u64;
    for (idx, c) in contacts.into_iter().enumerate() {
        let path = slugs.slug_for(&c);
        progress.on_progress(ProgressEvent {
            stage: ProgressStage::Import,
            current: idx as u64,
            total,
            label: Some(if c.display_name.is_empty() {
                path.clone()
            } else {
                c.display_name.clone()
            }),
            eta_secs: None,
        });
        let exists = workspace.exists(&path);

        if exists && !opts.overwrite {
            summary.outcomes.push(ImportOutcome::Skipped {
                path,
                reason: "exists".into(),
            });
            continue;
        }

        let body = render_markdown(&c, &ctx);
        let written = if exists {
            workspace.write_text(&path, &body)
        } else {
            workspace.create_file(&path, &body)
        };
        let outcome = match written {
            Ok(()) if exists => ImportOutcome::Overwrote { path },
            Ok(()) => ImportOutcome::Wrote { path },
            Err(ChanError::PathAlreadyExists(_)) if !exists => ImportOutcome::Skipped {
                path,
                reason: "exists".into(),
            },
            Err(e) => ImportOutcome::Failed {
                name: c.display_name,
                reason: e.to_string(),
            },
        };
        summary.outcomes.push(outcome);
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contacts::google::parse_google_csv;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A file another program writes at a contact's name after the import
    /// looked and found none, just before the import's file would take the
    /// name, is kept, and the contact is skipped as existing, whether or not
    /// the import may overwrite: the user never chose to replace that file.
    #[test]
    fn a_file_that_appears_after_the_look_is_kept_and_skipped() {
        for overwrite in [false, true] {
            let cfg = tempfile::TempDir::new().unwrap();
            let root = tempfile::TempDir::new().unwrap();
            let library = crate::Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            let contacts =
                parse_google_csv("Name,E-mail 1 - Value\nJane Doe,jane@x.com\n".as_bytes())
                    .unwrap();
            let target = root.path().join("Contacts/Jane Doe.md");
            let fired = Arc::new(AtomicBool::new(false));
            let _hook =
                crate::judged_publish_hooks::set(&workspace.root().join("Contacts/Jane Doe.md"), {
                    let (target, fired) = (target.clone(), Arc::clone(&fired));
                    move || {
                        fired.store(true, Ordering::SeqCst);
                        std::fs::write(target, "theirs").expect("write theirs");
                    }
                });

            let summary = workspace
                .import_contacts("Contacts", contacts, ImportOpts { overwrite })
                .unwrap();

            assert!(fired.load(Ordering::SeqCst), "overwrite {overwrite}");
            assert!(
                matches!(
                    summary.outcomes.as_slice(),
                    [ImportOutcome::Skipped { path, reason }]
                        if path == "Contacts/Jane Doe.md" && reason == "exists"
                ),
                "overwrite {overwrite}: {:?}",
                summary.outcomes
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
            let temporaries: Vec<_> = std::fs::read_dir(root.path().join("Contacts"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| crate::fs_ops::is_atomic_write_temp_name(&name.to_string_lossy()))
                .collect();
            assert_eq!(temporaries, Vec::<std::ffi::OsString>::new());
        }
    }
}
