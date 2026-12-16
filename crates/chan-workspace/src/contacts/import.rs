// Import orchestrator. The pure parser + emitter + slug live in
// sibling modules; this one wires them together with a `Workspace`.
//
// Flow:
//   1. Ensure the destination directory exists (create_dir_all).
//   2. Stamp `imported_at` once per batch so all files in the run
//      share a timestamp (useful when grepping later).
//   3. For each contact, take a path from the slug allocator: the
//      contact's natural name, or a " (N)" suffix nothing held when the
//      allocator looked (an entry of any kind holds a name).
//   4. Write or skip per opts, and record the outcome. Only a natural
//      name that something holds is the caller's `overwrite` flag to
//      decide: replaced with it, skipped without it. Every other path
//      is created exclusively whatever `overwrite` says: an entry
//      another program puts at the name before the create is kept and
//      the contact is skipped, since the user never chose to replace
//      it.
//
// Errors from the per-file write are captured per-contact rather
// than aborting the whole batch; one weird name shouldn't cost the
// user 200 imports. The orchestrator only returns `Err` for setup
// failures (the destination dir can't be created, etc).

use chrono::Utc;

use crate::error::{ChanError, Result};
use crate::workspace::Workspace;

use super::emit::{render_markdown, EmitContext};
use super::slug::{Slug, SlugAllocator};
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
    // SlugAllocator's doc for the no-pre-seed rationale. A directory or
    // a link holds a name as much as a file does, so the looks ask
    // `stat`, which answers for an entry of any kind without following
    // a link.
    let on_disk = |p: &str| workspace.stat(p).is_ok();
    let mut slugs = SlugAllocator::new(&dir, &on_disk);

    let total = contacts.len() as u64;
    for (idx, c) in contacts.into_iter().enumerate() {
        let (path, natural) = match slugs.allocate(&c) {
            Slug::Natural(path) => (path, true),
            Slug::Suffixed(path) => (path, false),
        };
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
        // A suffix was chosen because nothing held it, so it is only
        // ever created: an entry that took it since is kept.
        let exists = natural && on_disk(&path);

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

    fn open_workspace() -> (tempfile::TempDir, tempfile::TempDir, Arc<Workspace>) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = crate::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    fn outcomes(summary: &ImportSummary) -> Vec<String> {
        summary
            .outcomes
            .iter()
            .map(|outcome| match outcome {
                ImportOutcome::Wrote { path } => format!("wrote {path}"),
                ImportOutcome::Overwrote { path } => format!("overwrote {path}"),
                ImportOutcome::Skipped { path, reason } => format!("skipped {path} ({reason})"),
                ImportOutcome::Failed { name, reason } => format!("failed {name} ({reason})"),
            })
            .collect()
    }

    /// Imports `csv` into `Contacts` and, when progress reports contact
    /// `at`, creates `rel` with `theirs` as another program would. Answers
    /// the summary and whether that file was created.
    fn import_creating_at_progress(
        workspace: &Workspace,
        csv: &str,
        overwrite: bool,
        at: u64,
        rel: &str,
    ) -> (ImportSummary, bool) {
        let created = Arc::new(AtomicBool::new(false));
        let progress = crate::progress::progress_fn({
            let (target, created) = (workspace.root().join(rel), Arc::clone(&created));
            move |event| {
                if event.current == at {
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target)
                        .expect("create theirs");
                    std::io::Write::write_all(&mut file, b"theirs").expect("write theirs");
                    created.store(true, Ordering::SeqCst);
                }
            }
        });
        let contacts = parse_google_csv(csv.as_bytes()).unwrap();
        let summary = workspace
            .import_contacts_with("Contacts", contacts, ImportOpts { overwrite }, &*progress)
            .unwrap();
        (summary, created.load(Ordering::SeqCst))
    }

    /// Two contacts share a name, and another program creates a file at the
    /// suffix chosen for the second while progress reports it. The suffix
    /// was chosen because nothing held it, so it is only ever created: the
    /// other program's file keeps its bytes and the contact is skipped as
    /// existing, whether or not the import may overwrite.
    #[test]
    fn a_file_at_a_chosen_suffix_is_kept_whatever_overwrite_says() {
        for overwrite in [false, true] {
            let (_cfg, root, workspace) = open_workspace();
            let (summary, created) = import_creating_at_progress(
                &workspace,
                "Name,E-mail 1 - Value\nJane,a@x.com\nJane,b@x.com\n",
                overwrite,
                1,
                "Contacts/Jane (2).md",
            );

            assert!(created, "overwrite {overwrite}");
            assert_eq!(
                outcomes(&summary),
                [
                    "wrote Contacts/Jane.md",
                    "skipped Contacts/Jane (2).md (exists)"
                ],
                "overwrite {overwrite}"
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join("Contacts/Jane (2).md")).unwrap(),
                "theirs",
                "overwrite {overwrite}"
            );
        }
    }

    /// A file another program creates at a contact's own name while progress
    /// reports it is overwritten when the import may overwrite, and kept with
    /// the contact skipped when it may not.
    #[test]
    fn a_file_at_a_natural_name_is_overwritten_only_when_allowed() {
        for overwrite in [false, true] {
            let (_cfg, root, workspace) = open_workspace();
            let (summary, created) = import_creating_at_progress(
                &workspace,
                "Name,E-mail 1 - Value\nJane,a@x.com\n",
                overwrite,
                0,
                "Contacts/Jane.md",
            );

            assert!(created, "overwrite {overwrite}");
            let expected = if overwrite {
                "overwrote Contacts/Jane.md"
            } else {
                "skipped Contacts/Jane.md (exists)"
            };
            assert_eq!(outcomes(&summary), [expected]);
            let now = std::fs::read_to_string(root.path().join("Contacts/Jane.md")).unwrap();
            if overwrite {
                assert!(now.contains("# Jane"), "{now}");
            } else {
                assert_eq!(now, "theirs");
            }
        }
    }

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
