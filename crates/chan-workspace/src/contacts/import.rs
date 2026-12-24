// Import orchestrator. The pure parser + emitter + slug live in
// sibling modules; this one wires them together with a `Workspace`.
//
// An import is a plan and one apply per note, so a caller that admits
// its writes in bounded chunks (the server) can plan with nothing held
// and apply each note under its own admission:
//   1. The plan makes nothing. It stamps `imported_at` once, so every
//      note of the import shares a timestamp (useful when grepping
//      later), and takes each contact's path from the slug allocator:
//      the contact's natural name, or a " (N)" suffix nothing held when
//      the allocator looked (an entry of any kind holds a name).
//   2. `run` makes the folder and its missing ancestors, then applies
//      each note, reporting progress before each.
//   3. An apply looks at the name again, then writes or skips per opts.
//      Only a natural name that something holds is the caller's
//      `overwrite` flag to decide: replaced with it, skipped without
//      it. Every other path is created exclusively whatever `overwrite`
//      says, in a folder that must exist: an entry another program puts
//      at the name before the create is kept and the contact is
//      skipped, since the user never chose to replace it.
//
// Errors from the per-file write are captured per-contact rather
// than aborting the whole batch; one weird name shouldn't cost the
// user 200 imports. The orchestrator only returns `Err` for setup
// failures (a folder name the sandbox refuses, a folder that can't be
// created).

use chrono::Utc;

use crate::error::{ChanError, Result};
use crate::fs_ops;
use crate::workspace::Workspace;

use super::emit::{render_markdown, EmitContext};
use super::slug::{Slug, SlugAllocator};
use super::{Contact, ContactsPlan, ImportOpts, ImportOutcome, ImportSummary, PlannedContact};

pub fn run(
    workspace: &Workspace,
    dir: &str,
    contacts: Vec<Contact>,
    opts: ImportOpts,
    progress: &dyn crate::progress::ProgressCallback,
) -> Result<ImportSummary> {
    use crate::progress::{ProgressEvent, ProgressStage};
    let plan = plan(workspace, dir, contacts, opts)?;
    if !plan.dir.is_empty() {
        workspace.create_dir(&plan.dir)?;
    }

    let total = plan.notes.len() as u64;
    let outcomes = plan
        .notes
        .iter()
        .enumerate()
        .map(|(index, note)| {
            progress.on_progress(ProgressEvent {
                stage: ProgressStage::Import,
                current: index as u64,
                total,
                label: Some(if note.display_name.is_empty() {
                    note.path.clone()
                } else {
                    note.display_name.clone()
                }),
                eta_secs: None,
            });
            apply(workspace, &plan, index)
        })
        .collect();
    Ok(ImportSummary { outcomes })
}

/// Every note's path and body, with nothing made and nothing held. The
/// folder is validated as the sandbox validates any path and spelled as a
/// workspace key, so a folder name the sandbox refuses is the plan's error.
pub(crate) fn plan(
    workspace: &Workspace,
    dir: &str,
    contacts: Vec<Contact>,
    opts: ImportOpts,
) -> Result<ContactsPlan> {
    let dir = match dir.trim_matches('/') {
        "" => String::new(),
        dir => fs_ops::rel_path_text(&fs_ops::validate_rel(dir)?),
    };
    let ctx = EmitContext {
        imported_at: Utc::now(),
    };

    // Natural-slug picks deliberately land on existing files so the
    // skip/overwrite decision applies to the exact name; see
    // SlugAllocator's doc for the no-pre-seed rationale. A directory or
    // a link holds a name as much as a file does, so the looks ask
    // `stat`, which answers for an entry of any kind without following
    // a link.
    let on_disk = |p: &str| workspace.stat(p).is_ok();
    let mut slugs = SlugAllocator::new(&dir, &on_disk);
    let notes = contacts
        .into_iter()
        .map(|c| {
            let (path, natural) = match slugs.allocate(&c) {
                Slug::Natural(path) => (path, true),
                Slug::Suffixed(path) => (path, false),
            };
            PlannedContact {
                replaces: natural && opts.overwrite && on_disk(&path),
                body: render_markdown(&c, &ctx),
                path,
                display_name: c.display_name,
                natural,
            }
        })
        .collect();
    Ok(ContactsPlan {
        dir,
        overwrite: opts.overwrite,
        notes,
    })
}

/// The look at the name and the one write of note `index`. Makes no
/// folder of its own and reports no progress.
pub(crate) fn apply(workspace: &Workspace, plan: &ContactsPlan, index: usize) -> ImportOutcome {
    let Some(note) = plan.notes.get(index) else {
        return ImportOutcome::Failed {
            name: String::new(),
            reason: format!(
                "no contact {index} in an import of {} contacts",
                plan.notes.len()
            ),
        };
    };
    // A suffix was chosen because nothing held it, so it is only ever
    // created: an entry that took it since is kept. The plan's own look
    // is a moment past; only this one decides.
    let exists = note.natural && workspace.stat(&note.path).is_ok();
    let path = note.path.clone();
    if exists && !plan.overwrite {
        return ImportOutcome::Skipped {
            path,
            reason: "exists".into(),
        };
    }

    let written = if exists {
        workspace.write_text(&note.path, &note.body)
    } else {
        workspace.create_file_in_existing(&note.path, &note.body)
    };
    match written {
        Ok(()) if exists => ImportOutcome::Overwrote { path },
        Ok(()) => ImportOutcome::Wrote { path },
        Err(ChanError::PathAlreadyExists(_)) if !exists => ImportOutcome::Skipped {
            path,
            reason: "exists".into(),
        },
        Err(e) => ImportOutcome::Failed {
            name: note.display_name.clone(),
            reason: e.to_string(),
        },
    }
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

    fn described(outcome: &ImportOutcome) -> String {
        match outcome {
            ImportOutcome::Wrote { path } => format!("wrote {path}"),
            ImportOutcome::Overwrote { path } => format!("overwrote {path}"),
            ImportOutcome::Skipped { path, reason } => format!("skipped {path} ({reason})"),
            ImportOutcome::Failed { name, reason } => format!("failed {name} ({reason})"),
        }
    }

    fn outcomes(summary: &ImportSummary) -> Vec<String> {
        summary.outcomes.iter().map(described).collect()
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

    fn named(names: &[&str]) -> Vec<Contact> {
        names
            .iter()
            .map(|name| Contact {
                display_name: (*name).into(),
                ..Default::default()
            })
            .collect()
    }

    fn planned(workspace: &Workspace, dir: &str, names: &[&str], overwrite: bool) -> ContactsPlan {
        workspace
            .plan_contacts_import(dir, named(names), ImportOpts { overwrite })
            .unwrap()
    }

    fn paths(plan: &ContactsPlan) -> Vec<&str> {
        plan.notes().iter().map(PlannedContact::path).collect()
    }

    /// The names in `dir`, sorted.
    fn entries(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn read(root: &tempfile::TempDir, rel: &str) -> String {
        std::fs::read_to_string(root.path().join(rel)).unwrap()
    }

    #[test]
    fn the_contacts_plan_types_can_be_sent_to_and_shared_with_another_thread() {
        fn sendable<T: Send + Sync + 'static>() {}
        sendable::<ContactsPlan>();
        sendable::<PlannedContact>();
    }

    /// Each contact takes its own name whatever is on disk there, and a
    /// second contact of one name takes the first `" (N)"` suffix that
    /// neither the batch nor the disk holds, in input order.
    #[test]
    fn a_plan_names_each_contact_by_its_own_name_or_a_suffix_free_in_the_batch_and_on_disk() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir(root.path().join("Contacts")).unwrap();
        std::fs::write(root.path().join("Contacts/Jane (2).md"), "theirs").unwrap();
        std::fs::write(root.path().join("Contacts/Bob.md"), "theirs").unwrap();

        let plan = planned(
            &workspace,
            "Contacts",
            &["Jane", "Bob", "Jane", "Jane"],
            false,
        );

        assert_eq!(plan.dir(), "Contacts");
        let notes: Vec<_> = plan
            .notes()
            .iter()
            .map(|note| (note.path(), note.display_name(), note.natural()))
            .collect();
        assert_eq!(
            notes,
            [
                ("Contacts/Jane.md", "Jane", true),
                ("Contacts/Bob.md", "Bob", true),
                ("Contacts/Jane (3).md", "Jane", false),
                ("Contacts/Jane (4).md", "Jane", false),
            ]
        );
    }

    /// The folder and the paths are spelled as workspace keys whatever
    /// spelling the caller gave, the root is `""`, and a folder name the
    /// sandbox refuses is the plan's error.
    #[test]
    fn a_plan_spells_its_folder_and_paths_as_workspace_keys() {
        let (_cfg, _root, workspace) = open_workspace();
        for (dir, folder, path) in [
            (
                "/./Contacts//People/",
                "Contacts/People",
                "Contacts/People/Jane.md",
            ),
            (
                "Contacts/./People",
                "Contacts/People",
                "Contacts/People/Jane.md",
            ),
            ("", "", "Jane.md"),
            ("/", "", "Jane.md"),
        ] {
            let plan = planned(&workspace, dir, &["Jane"], false);
            assert_eq!((plan.dir(), paths(&plan)), (folder, vec![path]), "{dir:?}");
        }
        let refused =
            workspace.plan_contacts_import("../out", named(&["Jane"]), ImportOpts::default());
        assert!(matches!(refused, Err(ChanError::PathEscape)), "{refused:?}");
    }

    /// Every body of one plan carries the same `imported_at`, and each is
    /// its own contact's note.
    #[test]
    fn every_note_of_a_plan_carries_one_import_time() {
        let (_cfg, _root, workspace) = open_workspace();
        let names = ["Ann", "Bob", "Cy", "Dee", "Eve"];

        let plan = planned(&workspace, "Contacts", &names, false);

        let times: Vec<&str> = plan
            .notes()
            .iter()
            .map(|note| {
                note.body()
                    .lines()
                    .find(|line| line.trim_start().starts_with("imported_at: "))
                    .unwrap_or("")
            })
            .collect();
        assert!(!times[0].is_empty(), "{}", plan.notes()[0].body());
        assert!(times.iter().all(|time| *time == times[0]), "{times:?}");
        for (note, name) in plan.notes().iter().zip(names) {
            assert!(
                note.body().contains(&format!("\n# {name}\n")),
                "{}",
                note.body()
            );
        }
    }

    /// `replaces` is true only for a contact's own name that something has
    /// on disk, and only when the import may overwrite.
    #[test]
    fn a_plan_replaces_only_a_contacts_own_name_on_disk_and_only_with_overwrite() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir(root.path().join("Contacts")).unwrap();
        std::fs::write(root.path().join("Contacts/Jane.md"), "theirs").unwrap();

        for (overwrite, expected) in [(false, [false, false, false]), (true, [true, false, false])]
        {
            let plan = planned(&workspace, "Contacts", &["Jane", "Jane", "Bob"], overwrite);
            let replaces: Vec<bool> = plan.notes().iter().map(PlannedContact::replaces).collect();
            assert_eq!(replaces, expected, "overwrite {overwrite}");
        }
    }

    /// A plan makes nothing: a folder that is missing when it is planned is
    /// still missing after it, and the workspace holds what it held.
    #[test]
    fn planning_an_import_makes_nothing() {
        let (_cfg, root, workspace) = open_workspace();
        let before = entries(root.path());

        let plan = planned(&workspace, "People/Contacts", &["Jane", "Jane"], true);

        assert_eq!(
            paths(&plan),
            ["People/Contacts/Jane.md", "People/Contacts/Jane (2).md"]
        );
        assert!(!root.path().join("People").exists());
        assert_eq!(entries(root.path()), before);
    }

    #[test]
    fn applying_a_note_at_a_free_name_writes_its_body() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir(root.path().join("Contacts")).unwrap();
        let plan = planned(&workspace, "Contacts", &["Jane"], false);

        let outcome = workspace.apply_contact(&plan, 0);

        assert_eq!(described(&outcome), "wrote Contacts/Jane.md");
        assert_eq!(read(&root, "Contacts/Jane.md"), plan.notes()[0].body());
    }

    #[test]
    fn applying_a_note_over_its_own_name_overwrites_it_when_allowed() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir(root.path().join("Contacts")).unwrap();
        std::fs::write(root.path().join("Contacts/Jane.md"), "theirs").unwrap();
        let plan = planned(&workspace, "Contacts", &["Jane"], true);

        let outcome = workspace.apply_contact(&plan, 0);

        assert_eq!(described(&outcome), "overwrote Contacts/Jane.md");
        assert_eq!(read(&root, "Contacts/Jane.md"), plan.notes()[0].body());
    }

    #[test]
    fn applying_a_note_over_its_own_name_without_overwrite_skips_it() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir(root.path().join("Contacts")).unwrap();
        std::fs::write(root.path().join("Contacts/Jane.md"), "theirs").unwrap();
        let plan = planned(&workspace, "Contacts", &["Jane"], false);

        let outcome = workspace.apply_contact(&plan, 0);

        assert_eq!(described(&outcome), "skipped Contacts/Jane.md (exists)");
        assert_eq!(read(&root, "Contacts/Jane.md"), "theirs");
    }

    /// The apply decides by what is at a contact's own name when it writes,
    /// not by what the plan saw: a file another program puts there after
    /// the plan is overwritten only when allowed, and a file removed after
    /// the plan leaves a name the note is created at.
    #[test]
    fn applying_a_note_looks_at_its_own_name_again_at_the_write() {
        for overwrite in [false, true] {
            let (_cfg, root, workspace) = open_workspace();
            std::fs::create_dir(root.path().join("Contacts")).unwrap();
            let plan = planned(&workspace, "Contacts", &["Jane"], overwrite);
            std::fs::write(root.path().join("Contacts/Jane.md"), "theirs").unwrap();

            let outcome = workspace.apply_contact(&plan, 0);

            let (expected, now) = if overwrite {
                ("overwrote Contacts/Jane.md", plan.notes()[0].body())
            } else {
                ("skipped Contacts/Jane.md (exists)", "theirs")
            };
            assert_eq!(described(&outcome), expected, "overwrite {overwrite}");
            assert_eq!(
                read(&root, "Contacts/Jane.md"),
                now,
                "overwrite {overwrite}"
            );
        }

        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir(root.path().join("Contacts")).unwrap();
        std::fs::write(root.path().join("Contacts/Jane.md"), "theirs").unwrap();
        let plan = planned(&workspace, "Contacts", &["Jane"], true);
        assert!(plan.notes()[0].replaces());
        std::fs::remove_file(root.path().join("Contacts/Jane.md")).unwrap();

        let outcome = workspace.apply_contact(&plan, 0);

        assert_eq!(described(&outcome), "wrote Contacts/Jane.md");
        assert_eq!(read(&root, "Contacts/Jane.md"), plan.notes()[0].body());
    }

    /// A suffix is only ever created: a file another program puts at it
    /// after the plan is kept and the contact is skipped as existing,
    /// whether or not the import may overwrite.
    #[test]
    fn applying_a_suffix_taken_after_the_plan_skips_it_whatever_overwrite_says() {
        for overwrite in [false, true] {
            let (_cfg, root, workspace) = open_workspace();
            std::fs::create_dir(root.path().join("Contacts")).unwrap();
            let plan = planned(&workspace, "Contacts", &["Jane", "Jane"], overwrite);
            assert_eq!(plan.notes()[1].path(), "Contacts/Jane (2).md");
            std::fs::write(root.path().join("Contacts/Jane (2).md"), "theirs").unwrap();

            let outcome = workspace.apply_contact(&plan, 1);

            assert_eq!(
                described(&outcome),
                "skipped Contacts/Jane (2).md (exists)",
                "overwrite {overwrite}"
            );
            assert_eq!(
                read(&root, "Contacts/Jane (2).md"),
                "theirs",
                "overwrite {overwrite}"
            );
        }
    }

    /// The apply makes no folder: a note whose folder was removed after the
    /// plan fails with the folder's absence, and nothing is made in its
    /// place, its ancestors included.
    #[test]
    fn applying_a_note_whose_folder_is_gone_fails_it_and_makes_no_folder() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir_all(root.path().join("People/Contacts")).unwrap();
        let plan = planned(&workspace, "People/Contacts", &["Jane", "Jane"], true);
        std::fs::remove_dir_all(root.path().join("People")).unwrap();

        let applied: Vec<String> = (0..2)
            .map(|index| described(&workspace.apply_contact(&plan, index)))
            .collect();

        assert_eq!(
            applied,
            [
                "failed Jane (io error: not found: People/Contacts)",
                "failed Jane (io error: not found: People/Contacts)",
            ]
        );
        assert!(!root.path().join("People").exists());
    }

    /// An index the plan has no note for answers `Failed` with no contact
    /// named, rather than panicking, and makes nothing. The apply runs on a
    /// thread of its own so that a panic there is an answer this test
    /// checks.
    #[test]
    fn applying_an_index_past_the_plan_fails_without_a_panic() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::create_dir(root.path().join("Contacts")).unwrap();
        let plan = planned(&workspace, "Contacts", &["Jane"], false);

        let applied = std::thread::spawn({
            let workspace = Arc::clone(&workspace);
            move || workspace.apply_contact(&plan, 1)
        })
        .join();

        assert!(
            matches!(
                &applied,
                Ok(ImportOutcome::Failed { name, reason })
                    if name.is_empty() && reason == "no contact 1 in an import of 1 contacts"
            ),
            "{applied:?}"
        );
        assert_eq!(entries(&root.path().join("Contacts")), Vec::<String>::new());
    }

    #[test]
    fn an_import_makes_its_folder_and_the_missing_ones_above_it() {
        let (_cfg, root, workspace) = open_workspace();

        let summary = workspace
            .import_contacts("People/Contacts", named(&["Jane"]), ImportOpts::default())
            .unwrap();

        assert_eq!(outcomes(&summary), ["wrote People/Contacts/Jane.md"]);
        assert!(root.path().join("People/Contacts/Jane.md").is_file());
    }

    #[test]
    fn an_import_into_the_root_makes_no_folder() {
        let (_cfg, root, workspace) = open_workspace();

        let imported = workspace
            .import_contacts("/", named(&["Jane"]), ImportOpts::default())
            .map(|summary| outcomes(&summary))
            .map_err(|error| error.to_string());

        assert_eq!(imported, Ok(vec!["wrote Jane.md".to_string()]));
        assert!(root.path().join("Jane.md").is_file());
    }

    /// A folder that cannot be made, a file having its name, is the
    /// import's error before any contact is reported or written.
    #[test]
    fn a_folder_that_cannot_be_made_fails_the_import_before_any_contact() {
        let (_cfg, root, workspace) = open_workspace();
        std::fs::write(root.path().join("Contacts"), "a file").unwrap();
        let events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let progress = crate::progress::progress_fn({
            let events = Arc::clone(&events);
            move |_| {
                events.fetch_add(1, Ordering::SeqCst);
            }
        });

        let imported = workspace.import_contacts_with(
            "Contacts",
            named(&["Jane"]),
            ImportOpts::default(),
            &*progress,
        );

        assert!(imported.is_err(), "{imported:?}");
        assert_eq!(events.load(Ordering::SeqCst), 0);
        assert_eq!(read(&root, "Contacts"), "a file");
    }

    /// The import makes its folder once, before the first contact: a folder
    /// another program removes after that fails every contact left with the
    /// folder's absence, and is not made again.
    #[test]
    fn a_folder_removed_after_the_import_made_it_fails_the_contacts_left() {
        let (_cfg, root, workspace) = open_workspace();
        let progress = crate::progress::progress_fn({
            let folder = root.path().join("Contacts");
            move |event| {
                if event.current == 0 {
                    std::fs::remove_dir(&folder).expect("remove the folder");
                }
            }
        });

        let summary = workspace
            .import_contacts_with(
                "Contacts",
                named(&["Jane", "Bob"]),
                ImportOpts { overwrite: true },
                &*progress,
            )
            .unwrap();

        assert_eq!(
            outcomes(&summary),
            [
                "failed Jane (io error: not found: Contacts)",
                "failed Bob (io error: not found: Contacts)",
            ]
        );
        assert!(!root.path().join("Contacts").exists());
    }

    /// Each contact is reported once the folder is made and before its note
    /// is looked at and written, labelled by its display name, or by its
    /// note's path where the name is empty.
    #[test]
    fn each_contact_is_reported_once_its_folder_is_made_and_before_its_note_is_written() {
        let (_cfg, root, workspace) = open_workspace();
        let contacts = vec![
            Contact {
                display_name: "Jane".into(),
                ..Default::default()
            },
            Contact {
                emails: vec![crate::contacts::EmailAddress {
                    value: "x@y.com".into(),
                    label: None,
                }],
                ..Default::default()
            },
        ];
        let notes = ["Contacts/Jane.md", "Contacts/x.md"];
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress = crate::progress::progress_fn({
            let (root, seen) = (root.path().to_path_buf(), Arc::clone(&seen));
            move |event| {
                let note = notes
                    .get(event.current as usize)
                    .map(|note| root.join(note).exists());
                seen.lock().unwrap().push((
                    event.current,
                    event.total,
                    event.label,
                    root.join("Contacts").is_dir(),
                    note,
                ));
            }
        });

        let summary = workspace
            .import_contacts_with("Contacts", contacts, ImportOpts::default(), &*progress)
            .unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            [
                (0, 2, Some("Jane".to_string()), true, Some(false)),
                (1, 2, Some("Contacts/x.md".to_string()), true, Some(false)),
            ]
        );
        assert_eq!(
            outcomes(&summary),
            ["wrote Contacts/Jane.md", "wrote Contacts/x.md"]
        );
    }
}
