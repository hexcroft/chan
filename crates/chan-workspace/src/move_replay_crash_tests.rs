//! Stop a real writer at each sync and its neighboring effects. The trace
//! of an uninterrupted run supplies occurrence numbers, including those
//! of repeated operations such as the removal of five source files. The
//! expected end and the required steps come from the fixture itself.

use super::*;
use crate::move_intent::part_rel;
use crate::{MoveAlias, MovedPart, PartKind, PrivateDebt};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::fs;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    File,
    Folder,
    Aliased,
    FileCase,
    FolderCase,
    #[cfg(unix)]
    Link,
    #[cfg(unix)]
    Spare,
}

impl Shape {
    fn ends(self) -> (&'static str, &'static str) {
        match self {
            Self::File => (FILE, "new/deep/a.md"),
            Self::Folder => (FOLDER, FOLDER_MOVED),
            Self::Aliased => (FILE, "notes/b.md"),
            Self::FileCase => (FILE, CASED),
            Self::FolderCase => (FOLDER, "notes/D"),
            #[cfg(unix)]
            Self::Link => (FILE, MOVED),
            #[cfg(unix)]
            Self::Spare => (FILE, CASED),
        }
    }

    fn leg(self) -> MoveLeg {
        match self {
            Self::File | Self::Folder | Self::Aliased => MoveLeg::Native,
            Self::FileCase | Self::FolderCase => MoveLeg::CaseOnly,
            #[cfg(unix)]
            Self::Link | Self::Spare => MoveLeg::Link,
        }
    }

    fn manifest(self) -> MoveManifest {
        let (from, to) = self.ends();
        let mut manifest = MoveManifest::default();
        let mut represent = |suffix: &str, kind, state| {
            let path = format!("{from}{suffix}");
            let new_path = format!("{to}{suffix}");
            manifest.sources.push(MoveSource {
                path: path.clone(),
                new_path: new_path.clone(),
                kind,
                state,
                vouched: None,
            });
            let mut include = |part| {
                let image = |path| {
                    let bytes = stored(path, part);
                    (Sha256::digest(&bytes).into(), bytes.len() as u64)
                };
                let record = matches!(part, PartKind::Document | PartKind::Scene);
                manifest.files.push(MovedPart {
                    path: path.clone(),
                    new_path: new_path.clone(),
                    part,
                    before: image(&path),
                    after: image(&new_path),
                    old_token: record.then(|| serde_json::to_string(&path).unwrap()),
                });
            };
            if kind == SourceKind::Drawing {
                include(PartKind::Scene);
            } else {
                manifest.lineages.push(MovedLineage {
                    path: path.clone(),
                    new_path: new_path.clone(),
                    epoch: EPOCH.to_string(),
                });
                include(PartKind::Lineage);
                include(PartKind::Tail);
                if state != SourceState::Clean {
                    include(PartKind::Document);
                    include(PartKind::Journal);
                }
            }
        };
        if from == FOLDER {
            represent("/sub/a.md", SourceKind::Document, SourceState::Clean);
            represent("/sub/b.md", SourceKind::Document, SourceState::Dirty);
            represent("/sub/c.md", SourceKind::Document, SourceState::Conflicted);
            represent("/sub/d.excalidraw", SourceKind::Drawing, SourceState::Dirty);
        } else {
            represent("", SourceKind::Document, SourceState::Dirty);
        }

        // Vary the store spelling independently of the user's. On a
        // folding store only the spelling in the listing distinguishes
        // the two ends of these legs.
        if to.starts_with("notes/") {
            manifest.lineage_tmp = true;
            manifest.aliases = if from == FOLDER {
                ["documents", "scenes"]
                    .map(|dir| MoveAlias {
                        from: format!("v1/{dir}/{from}"),
                        to: format!("v1/{dir}/{to}"),
                    })
                    .to_vec()
            } else {
                [PartKind::Journal, PartKind::Document]
                    .map(|part| MoveAlias {
                        from: part_rel(from, part).unwrap(),
                        to: part_rel(to, part).unwrap(),
                    })
                    .to_vec()
            };
        }
        manifest
    }

    fn seed(self) -> Tree {
        let tree = match std::env::var_os("CHAN_CASEFOLD_TEST_DIR") {
            Some(base) if self.leg() == MoveLeg::CaseOnly => {
                let home = tempfile::TempDir::new_in(&base).unwrap();
                let root = tempfile::TempDir::new_in(&base).unwrap();
                fs::create_dir(root.path().join("notes")).unwrap();
                assert!(
                    root.path().join("NOTES").exists(),
                    "the directory must fold case"
                );
                let config = home.path().join("config.toml");
                let library = Library::open_at(config.clone()).unwrap();
                library.register_workspace(root.path()).unwrap();
                let workspace = open(&library, root.path());
                Tree {
                    config,
                    key: workspace.root().to_path_buf(),
                    store: workspace.editor_sessions().unwrap().root().to_path_buf(),
                    root,
                    _home: home,
                }
            }
            _ => tree(),
        };
        if self.ends().0 == FOLDER {
            with_folder(&tree);
            fs::create_dir(tree.disk("notes/d/sub")).unwrap();
        }
        let manifest = self.manifest();
        for source in &manifest.sources {
            fs::write(tree.disk(&source.path), TEXT).unwrap();
        }
        for part in &manifest.files {
            let file = tree.store.join(part_rel(&part.path, part.part).unwrap());
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, stored(&part.path, part.part)).unwrap();
        }
        tree
    }

    fn publish(self, workspace: &Workspace) -> PublishedMove {
        let (from, to) = self.ends();
        // A real folding volume takes the branch by its own lookup.
        let case = to == CASED || self == Self::FolderCase;
        let _case = (case && !workspace.root().join(to).exists())
            .then(|| move_hooks::feed_case_only(workspace.root(), from));
        let class = MoveClass::classify(workspace, from, to).unwrap();
        if self == Self::File {
            fs::create_dir_all(workspace.root().join("new/deep")).unwrap();
        }
        let rename = workspace.plan_rename(from, to, None, &|| false).unwrap();
        let plan = workspace.plan_move(&class, &rename).unwrap();
        assert_eq!(plan.arm(), MoveArm::Stable);
        let evidence = plan.read_sources(workspace, self.manifest()).unwrap();
        let sealed = plan.seal(workspace, evidence).unwrap();
        #[cfg(unix)]
        let _native = (self.leg() == MoveLeg::Link).then(crate::no_replace::native_off::scope);
        let published = match workspace.publish_move(sealed) {
            #[cfg(unix)]
            Err(MoveFault::NeedsSpare(mut sealed)) if self == Self::Spare => {
                done(sealed.switch_spare(workspace));
                workspace.publish_move(*sealed).unwrap()
            }
            other => other.unwrap(),
        };
        assert_eq!(published.leg(), self.leg());
        published
    }
}

fn stored(path: &str, part: PartKind) -> Vec<u8> {
    match part {
        PartKind::Document | PartKind::Scene => {
            format!(r#"{{"path":"{path}","text":"unsaved"}}"#).into_bytes()
        }
        PartKind::Journal => b"the journal\n".to_vec(),
        PartKind::Lineage => b"the history\n".to_vec(),
        PartKind::Tail => b"the tail\n".to_vec(),
    }
}

fn done<T>(result: Outcome<T>) -> T {
    result.into_result().unwrap()
}

fn complete(workspace: &Workspace, shape: Shape, mut published: PublishedMove) {
    let versions = shape
        .manifest()
        .lineages
        .into_iter()
        .map(|lineage| (lineage.path, Some(13)))
        .collect();
    done(published.install_root(workspace));
    let mut parts = published.verified_parts(workspace);
    while let Some(part) = parts.next_part() {
        done(parts.install(part.unwrap()));
    }
    done(published.mark_installed(workspace, &versions));
    done(published.remove_sources(workspace, 32));
    let mapping = done(published.commit(workspace));
    assert_eq!(mapping.lineages().count(), shape.manifest().lineages.len());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Move,
    Restore,
    Beside,
    Reverse,
    Release,
    Prune,
    #[cfg(unix)]
    Debt,
    #[cfg(unix)]
    Duplicate,
    #[cfg(unix)]
    Placeholder,
}

#[derive(Clone, Copy, Debug)]
struct Job(Shape, Action);

impl Job {
    fn setup_cut(self) -> Option<Point> {
        match self.1 {
            Action::Move | Action::Release | Action::Prune => None,
            Action::Reverse => Some(Point::SourcesRemoved),
            Action::Restore | Action::Beside => Some(match self.0.leg() {
                MoveLeg::CaseOnly => Point::CaseFirstSync,
                _ => Point::DetachSync,
            }),
            #[cfg(unix)]
            Action::Debt => Some(Point::PlaceholderCheck),
            #[cfg(unix)]
            Action::Duplicate => Some(Point::LinkDestSync),
            #[cfg(unix)]
            Action::Placeholder => Some(Point::NativeRename),
        }
    }

    fn prepare(self, test: &str, index: usize) -> (Tree, FileNumber) {
        let tree = self.0.seed();
        let (from, to) = self.0.ends();
        let number = FileNumber::at_path(&tree.disk(from)).unwrap().unwrap().0;
        if let Some(point) = self.setup_cut() {
            let killed = move_kill_tests::kill(
                test,
                &format!("setup-{index}"),
                &tree_at(point),
                &tree.config,
                tree.root.path(),
            );
            let mut expected = vec!["Stable".to_string()];
            if !matches!(point, Point::PlaceholderCheck | Point::NativeRename) {
                expected.push(format!("{:?}", self.0.leg()));
            }
            assert_eq!(killed.dispatch, expected, "{self:?} before replay");
            match self.1 {
                Action::Reverse => fs::rename(tree.disk(to), tree.disk(from)).unwrap(),
                Action::Beside => fs::write(tree.disk(from), "another writer\n").unwrap(),
                _ => {}
            }
        } else if self.1 != Action::Move {
            let library = Library::open_at(tree.config.clone()).unwrap();
            let workspace = open(&library, tree.root.path());
            let _volume = move_hooks::volume(&tree.key);
            let published = self.0.publish(&workspace);
            if self.1 == Action::Prune {
                complete(&workspace, self.0, published);
            } else {
                let record = published.intent().clone();
                drop(published);
                let store = workspace.move_store().unwrap();
                let path = record.sealed(PrivateRole::PrivateLeaf).unwrap();
                let debt = PrivateDebt::unproved(path, PrivateRole::PrivateLeaf);
                done(store.hold(&record, &record.pending_paths(), &[debt]));
                done(store.remove_open(&record));
            }
        }
        (tree, number)
    }

    fn execute(self, workspace: &Workspace) {
        match self.1 {
            Action::Move => complete(workspace, self.0, self.0.publish(workspace)),
            Action::Release => {
                let store = workspace.move_store().unwrap();
                let held = store.open_intents().unwrap().held.pop().unwrap();
                let retiring = done(store.advance_held(&held, FILE, None));
                let released = done(store.release_path(&retiring, FILE));
                let cleared = done(store.clear_private_debt(&released, released.debts()[0].path()));
                done(store.remove_held(&cleared));
            }
            Action::Prune => {
                let due = SystemTime::now() + std::time::Duration::from_secs(8 * 86400);
                assert_eq!(done(workspace.move_store().unwrap().prune_done(due)), 1);
            }
            _ => {
                let replay = workspace.replay_moves().unwrap();
                assert!(replay.pending.is_empty(), "{:?}", summary(&replay));
                assert!(replay.unreadable.is_empty(), "{:?}", summary(&replay));
            }
        }
    }
}

fn run_child(child: Child, jobs: &[Job]) -> ! {
    let library = Library::open_at(child.config().to_path_buf()).unwrap();
    let workspace = open(&library, child.root());
    let _volume = move_hooks::volume(workspace.root());
    let _dispatch = dispatching(workspace.root());
    let _armed = child.arm(&workspace);
    let scenario = child.scenario();
    let job = match scenario.strip_prefix("setup-") {
        Some(index) => Job(jobs[index.parse::<usize>().unwrap()].0, Action::Move),
        None => jobs[scenario.parse::<usize>().unwrap()],
    };
    job.execute(&workspace);
    panic!("the child ran past its cut in {job:?}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Seal,
    Leg,
    Install,
    Cleanup,
    Recovery,
}

#[derive(Debug)]
struct Cut {
    at: KillAt,
    dispatch: Vec<String>,
    landed: bool,
    debt: bool,
    held_steps: usize,
    pruned: bool,
    barrier: Option<String>,
}

// The first hook after a successful rename or link already sees the
// effect. In particular, a cut at DetachSync is still a source recovery,
// and a cut at LinkDestSync must finish at the destination.
fn cuts(job: Job, group: Group, log: &[(Point, String)]) -> Vec<Cut> {
    use Point::*;
    let mut group_now = if job.1 == Action::Move {
        Group::Seal
    } else {
        Group::Recovery
    };
    let mut dispatch = Vec::new();
    let mut landed = matches!(job.1, Action::Release | Action::Prune);
    let mut debt = false;
    #[cfg(unix)]
    {
        landed |= job.1 == Action::Duplicate;
        debt |= job.1 == Action::Debt;
    }
    let mut held_steps = 0;
    let mut pruned = false;
    let mut counts = HashMap::new();
    let mut rows = Vec::new();
    for (point, item) in log {
        let point = *point;
        let count = counts.entry(point).or_insert(0);
        *count += 1;
        match point {
            Classified(arm) => {
                dispatch.push(format!("{arm:?}"));
                continue;
            }
            LegTaken(leg) => {
                dispatch.push(format!("{leg:?}"));
                continue;
            }
            NativeRename | CaseFirstLeg if job.1 == Action::Move => group_now = Group::Leg,
            NativeSourceSync | CaseSecondSync | LinkDestSync => landed = true,
            PlaceholderFileSync => debt = true,
            Store(Stage::SwapDirSync) if job.1 == Action::Release => held_steps += 1,
            Store(Stage::SwapDirSync) => debt = false,
            Store(Stage::UnlinkDirSync) if job.1 == Action::Prune => pruned = true,
            Store(Stage::SwapTempSync)
                if group_now == Group::Install && item.starts_with("moves/") =>
            {
                group_now = Group::Cleanup;
            }
            _ => {}
        }
        let selected = match point {
            Store(stage) => matches!(
                stage,
                Stage::WalkMkdir
                    | Stage::WalkSync
                    | Stage::NewTempSync
                    | Stage::NewPublish
                    | Stage::NewDirSync
                    | Stage::NewClimbSync
                    | Stage::NewEnd
                    | Stage::SwapTempSync
                    | Stage::SwapReread
                    | Stage::SwapRename
                    | Stage::SwapDirSync
                    | Stage::SwapClimbSync
                    | Stage::SwapEnd
                    | Stage::ProveRead
                    | Stage::ProveFileSync
                    | Stage::ProveDirSync
                    | Stage::ProveClimbSync
                    | Stage::ProveEnd
                    | Stage::TreeRename
                    | Stage::TreeFromSync
                    | Stage::TreeToSync
                    | Stage::TreeEnd
                    | Stage::PlacedLook
                    | Stage::PlacedFileSync
                    | Stage::PlacedSync
                    | Stage::PlacedEnd
                    | Stage::DropReread
                    | Stage::Unlink
                    | Stage::UnlinkDirSync
            ),
            _ => matches!(
                point,
                ParentChainSync
                    | Planned
                    | SealCheck
                    | PlaceholderCreate
                    | PlaceholderFileSync
                    | PlaceholderDirSync
                    | PlaceholderCheck
                    | NativeRename
                    | NativeSourceSync
                    | NativeDestSync
                    | PlaceholderRemove
                    | PlaceholderRemoveSync
                    | ProbeLink
                    | ProbeLinkSync
                    | ProbeRemove
                    | ProbeRemoveSync
                    | Detach
                    | DetachSync
                    | LinkDest
                    | LinkDestSync
                    | PrivateRemove
                    | PrivateRemoveSync
                    | CaseFirstLeg
                    | CaseFirstSync
                    | CaseSecondLeg
                    | CaseSecondSync
                    | SpareRemove
                    | SpareRemoveSync
                    | Published
                    | RootInstalled
                    | PartInstalled
                    | PairRemove
                    | SourcesRemoved
                    | Finished
                    | Durable(_)
                    | VisibleSync
                    | RestoreSource
                    | RestoreSourceSync
                    | BesidePublish
                    | BesidePublishSync
                    | ReverseRoot
                    | IntentReplayed
            ),
        };
        if selected && group_now == group {
            let mut at = match point {
                Store(_) | Durable(_) | PairRemove | PartInstalled | ReverseRoot => store_at(point),
                _ => tree_at(point),
            };
            at.nth = *count;
            let barrier = match point {
                Store(Stage::NewDirSync | Stage::SwapDirSync) => {
                    Some(item.rsplit_once('/').unwrap().0.to_string())
                }
                _ => None,
            };
            rows.push(Cut {
                at,
                dispatch: dispatch.clone(),
                landed,
                debt,
                held_steps,
                pruned,
                barrier,
            });
        }
        if point == Published {
            group_now = Group::Install;
        }
    }

    // A missing step must not silently shrink the matrix.
    let count = |point| counts.get(&point).copied().unwrap_or(0usize);
    let once = |point| assert_eq!(count(point), 1, "{job:?} must reach {point:?} once");
    match job.1 {
        Action::Move => {
            once(Classified(MoveArm::Stable));
            once(LegTaken(job.0.leg()));
            once(Durable(Transition::Sealed));
            once(Durable(Transition::Installed));
            once(Durable(Transition::Completed));
            once(Published);
            once(SourcesRemoved);
            once(Finished);
            let pairs = if job.0.ends().0 == FOLDER { 5 } else { 2 };
            let aliases = job.0.manifest().aliases.len();
            assert_eq!(count(PairRemove), pairs);
            assert_eq!(count(PartInstalled), pairs + aliases);
            let legs = if aliases == 0 { 1 } else { 6 };
            assert_eq!(count(Store(Stage::TreeRename)), legs);
            if aliases == 0 {
                assert_eq!(count(Store(Stage::Unlink)), pairs);
                assert_eq!(count(Store(Stage::NewDirSync)), 1 + pairs);
            }
            match job.0.leg() {
                MoveLeg::Native => once(NativeSourceSync),
                MoveLeg::CaseOnly => {
                    once(CaseFirstSync);
                    once(CaseSecondSync);
                }
                MoveLeg::Link => {
                    once(ProbeLinkSync);
                    once(DetachSync);
                    once(LinkDestSync);
                    once(PrivateRemoveSync);
                    if job.0.ends().1 == CASED {
                        once(Durable(Transition::SpareSwitched));
                    }
                }
                MoveLeg::Replayed => unreachable!(),
            }
        }
        Action::Release => {
            once(Durable(Transition::HeldAdvanced));
            once(Durable(Transition::PathReleased));
            once(Durable(Transition::DebtCleared));
            once(Durable(Transition::HeldRemoved));
        }
        Action::Prune => once(Durable(Transition::DonePruned)),
        Action::Reverse => {
            once(ReverseRoot);
            once(Durable(Transition::OpenRemoved));
            assert_eq!(
                count(Store(Stage::TreeRename)),
                if job.0 == Shape::Aliased { 6 } else { 1 }
            );
        }
        Action::Restore => once(RestoreSourceSync),
        Action::Beside => {
            once(Durable(Transition::BesideRecorded));
            once(BesidePublishSync);
            once(Durable(Transition::Held));
        }
        #[cfg(unix)]
        Action::Debt => once(Durable(Transition::DebtRecorded)),
        #[cfg(unix)]
        Action::Duplicate => once(PrivateRemove),
        #[cfg(unix)]
        Action::Placeholder => once(PlaceholderRemove),
    }
    assert!(!rows.is_empty(), "no cuts in {group:?} for {job:?}");
    rows
}

// A lookup through an old spelling can reach the new entry on a folding
// volume. Check each component of the listing, including renamed folders.
fn spelled(root: &Path, rel: &str) -> bool {
    let mut dir = root.to_path_buf();
    for component in rel.split('/') {
        if !listed(&dir).iter().any(|name| name == component) {
            return false;
        }
        dir.push(component);
    }
    true
}

impl Job {
    fn verify_tree(self, tree: &Tree, number: FileNumber, cut: &Cut, held: &[HeldMove]) {
        let (from, to) = self.0.ends();
        let (here, gone) = if cut.landed { (to, from) } else { (from, to) };
        assert!(spelled(&tree.key, here), "{self:?} {cut:?} missing {here}");
        assert!(
            !spelled(&tree.key, gone),
            "{self:?} {cut:?} still at {gone}"
        );
        if self.1 == Action::Beside {
            assert_eq!(fs::read(tree.disk(from)).unwrap(), b"another writer\n");
            let beside: Vec<_> = listed(&tree.disk("notes"))
                .into_iter()
                .filter(|name| name != "a.md")
                .collect();
            assert_eq!(beside.len(), 1, "{self:?} {cut:?} {beside:?}");
            let path = tree.disk("notes").join(&beside[0]);
            assert_eq!(FileNumber::at_path(&path).unwrap().unwrap().0, number);
            assert_eq!(fs::read(path).unwrap(), TEXT.as_bytes());
        } else {
            let found = FileNumber::at_path(&tree.disk(here)).unwrap().unwrap();
            assert_eq!(found.0, number, "{self:?} {cut:?} {here}");
            if from == FOLDER {
                let plain = tree.disk(here).join("x.txt");
                assert_eq!(fs::read(plain).unwrap(), b"a plain file\n");
            }
            for source in self.0.manifest().sources {
                let path = if cut.landed {
                    source.new_path
                } else {
                    source.path
                };
                assert_eq!(
                    fs::read(tree.disk(&path)).unwrap(),
                    TEXT.as_bytes(),
                    "{path}"
                );
            }
        }

        let mut private = Vec::new();
        let dest = to.rsplit_once('/').unwrap().0;
        for dir in if dest == "notes" {
            vec![dest]
        } else {
            vec!["notes", dest]
        } {
            for name in listed(&tree.disk(dir)) {
                if crate::fs_ops::is_made_temp_name(&name) {
                    private.push(format!("{dir}/{name}"));
                }
            }
        }
        if cut.debt {
            assert_eq!(private.len(), 1);
            assert_eq!(held.len(), 1);
            assert!(held[0].paths().is_empty());
            assert_eq!(held[0].debts().len(), 1);
            assert_eq!(held[0].debts()[0].path(), private[0]);
            // The placeholder is created with mode 0. Check the entry
            // without opening it or following a replacement symlink.
            let entry = fs::symlink_metadata(tree.disk(&private[0])).unwrap();
            assert!(entry.is_file());
            assert_eq!(entry.len(), 0);
        } else {
            assert!(private.is_empty(), "{self:?} {cut:?} {private:?}");
        }

        // Releasing a held key is independent of installing any parts.
        let installed = cut.landed && self.1 != Action::Release;
        for file in self.0.manifest().files {
            let (here, gone) = if installed {
                (&file.new_path, &file.path)
            } else {
                (&file.path, &file.new_path)
            };
            let expected = part_rel(here, file.part).unwrap();
            let removed = part_rel(gone, file.part).unwrap();
            assert!(
                spelled(&tree.store, &expected),
                "{self:?} {cut:?} missing {expected}"
            );
            assert!(
                !spelled(&tree.store, &removed),
                "{self:?} {cut:?} still at {removed}"
            );
            assert_eq!(
                fs::read(tree.store.join(expected)).unwrap(),
                stored(here, file.part)
            );
        }
        assert!(listed(&tree.store.join("moves-tmp")).is_empty());
    }

    fn verify_replay(self, tree: &Tree, number: FileNumber, cut: &Cut, workspace: &Workspace) {
        let replay = workspace.replay_moves().unwrap();
        let found = summary(&replay);
        assert!(
            replay.unreadable.is_empty() && replay.pending.is_empty() && replay.live.is_empty(),
            "{self:?} {cut:?} {found:?}"
        );
        let held = self.1 == Action::Beside
            || cut.debt
            || (self.1 == Action::Release && cut.held_steps < 3);
        assert_eq!(
            replay.held.len(),
            usize::from(held),
            "{self:?} {cut:?} {found:?}"
        );
        if self.1 == Action::Beside {
            let paths = replay.held[0].paths();
            assert_eq!(paths.len(), 1);
            assert_eq!(paths[0].path, FILE);
            assert_eq!(paths[0].phase, HeldPhase::Pending);
            assert!(replay.held[0].debts().is_empty());
        }
        if self.1 == Action::Release && held {
            let paths = replay.held[0].paths();
            assert_eq!(paths.len(), 1);
            let phases = [HeldPhase::Pending, HeldPhase::Retiring, HeldPhase::Released];
            assert_eq!(paths[0].phase, phases[cut.held_steps]);
            assert_eq!(replay.held[0].debts().len(), 1);
        }
        let mapping = cut.landed && !cut.pruned && self.1 != Action::Release;
        assert_eq!(
            replay.resumed.len() + replay.completed.len(),
            usize::from(mapping),
            "{self:?} {cut:?} {found:?}"
        );
        for published in replay.resumed {
            assert_eq!(published.leg(), MoveLeg::Replayed);
            complete(workspace, self.0, published);
        }
        let store = workspace.move_store().unwrap();
        let scan = store.open_intents().unwrap();
        assert!(
            scan.intents.is_empty() && scan.unproved.is_empty() && scan.uncertain.is_empty(),
            "{self:?} {cut:?} {scan:?}"
        );
        assert_eq!(scan.held, replay.held);
        let mappings = store.done_mappings().unwrap();
        assert_eq!(mappings.len(), usize::from(mapping));
        if let Some(mapping) = mappings.first() {
            let histories: Vec<_> = mapping
                .lineages()
                .map(|(from, to, _, _)| (from.to_string(), to.to_string()))
                .collect();
            let expected: Vec<_> = self
                .0
                .manifest()
                .lineages
                .into_iter()
                .map(|lineage| (lineage.path, lineage.new_path))
                .collect();
            assert_eq!(histories, expected, "{self:?} {cut:?}");
        }
        self.verify_tree(tree, number, cut, &replay.held);
    }
}

impl Cut {
    fn fail_first(&self) -> Option<Fail> {
        if let Some(dir) = &self.barrier {
            return Some(Fail::barrier(dir));
        }
        let (scope, point) = match self.at.point {
            Point::NativeSourceSync
            | Point::NativeDestSync
            | Point::CaseSecondSync
            | Point::LinkDestSync => (Scope::Tree, Point::VisibleSync),
            Point::RestoreSourceSync
            | Point::PrivateRemoveSync
            | Point::PlaceholderRemoveSync
            | Point::SpareRemoveSync
            | Point::BesidePublishSync => (Scope::Tree, Point::PrivateRemoveSync),
            Point::Store(Stage::TreeFromSync | Stage::TreeToSync) => {
                (Scope::Store, Point::Store(Stage::PlacedSync))
            }
            _ => return None,
        };
        Some(Fail {
            scope,
            point,
            item: String::new(),
        })
    }
}

// A failed first barrier cannot retire the move. If the failure belongs
// to a moved part, the pass can hand a resumed move to its caller, but
// that caller must stop before writing the installed switch or a mapping.
fn interrupted(workspace: &Workspace, cut: &Cut) {
    let replay = workspace.replay_moves().unwrap();
    let found = summary(&replay);
    assert!(
        replay.completed.is_empty()
            && replay.restored.is_empty()
            && replay.unreadable.is_empty()
            && replay.held.is_empty(),
        "{cut:?} {found:?}"
    );
    if let Some(mut published) = replay.resumed.into_iter().next() {
        let failed = !matches!(published.install_root(workspace), Outcome::Done(())) || {
            let mut parts = published.verified_parts(workspace);
            let mut stopped = false;
            while let Some(part) = parts.next_part() {
                if !matches!(parts.install(part.unwrap()), Outcome::Done(())) {
                    stopped = true;
                    break;
                }
            }
            stopped
        };
        assert!(failed, "{cut:?} the unsynced installation was accepted");
    } else {
        assert_eq!(replay.pending.len(), 1, "{cut:?} {found:?}");
    }
}

fn matrix(name: &str, group: Group, jobs: &[Job]) {
    if let Some(child) = move_kill_tests::child() {
        run_child(child, jobs);
    }
    let test = move_kill_tests::test_path(module_path!(), name);
    for (index, &job) in jobs.iter().enumerate() {
        let rows = {
            let (tree, _) = job.prepare(&test, index);
            let library = Library::open_at(tree.config.clone()).unwrap();
            let workspace = open(&library, tree.root.path());
            let _volume = move_hooks::volume(&tree.key);
            let log = move_hooks::log(&[workspace.root(), &tree.store]);
            job.execute(&workspace);
            cuts(job, group, &log.entries())
        };
        let before = move_kill_tests::spawned();
        let picked = move_kill_tests::rows(rows.len());
        let expected = move_kill_tests::row_count(rows.len());
        assert_eq!(picked.len(), expected);
        let mut negatives = 0;
        for row in picked {
            let cut = &rows[row];
            let mut changes = vec![Change::Nothing, Change::Renumbered];
            if job.0 == Shape::Folder
                && matches!(
                    cut.at.point,
                    Point::NativeSourceSync
                        | Point::RootInstalled
                        | Point::Durable(Transition::Installed)
                )
            {
                changes.extend([
                    Change::EntryDevice,
                    Change::Bind,
                    Change::Root,
                    Change::FileThere,
                ]);
                if cfg!(any(target_os = "linux", target_os = "android")) {
                    changes.push(Change::Subvolume);
                }
                negatives += changes.len() - 2;
            }
            for change in changes {
                let (tree, number) = job.prepare(&test, index);
                let killed = move_kill_tests::kill(
                    &test,
                    &index.to_string(),
                    &cut.at,
                    &tree.config,
                    tree.root.path(),
                );
                assert_eq!(killed.dispatch, cut.dispatch, "{job:?} {cut:?}");
                let _volume = move_hooks::volume(&tree.key);
                let _changed = changed(change, &tree);
                if !matches!(change, Change::Nothing | Change::Renumbered) {
                    move_kill_tests::restarts(
                        &tree.config,
                        tree.root.path(),
                        &[],
                        |workspace, _| {
                            let replay = workspace.replay_moves().unwrap();
                            assert!(
                                replay.resumed.is_empty()
                                    && replay.completed.is_empty()
                                    && replay.restored.is_empty()
                                    && replay.unreadable.is_empty()
                                    && replay.held.len() + replay.pending.len() == 1,
                                "{cut:?} {change:?} {:?}",
                                summary(&replay)
                            );
                        },
                    );
                    continue;
                }
                let fails: Vec<_> = cut.fail_first().into_iter().collect();
                move_kill_tests::restarts(
                    &tree.config,
                    tree.root.path(),
                    &fails,
                    |workspace, pass| {
                        if pass == 0 && !fails.is_empty() {
                            interrupted(workspace, cut);
                        } else {
                            job.verify_replay(&tree, number, cut, workspace);
                        }
                    },
                );
            }
        }
        let children = if job.setup_cut().is_some() { 4 } else { 2 };
        assert_eq!(
            move_kill_tests::spawned() - before,
            expected * children + negatives,
            "{job:?}"
        );
        eprintln!(
            "{job:?} {group:?} {expected} cuts, {} children",
            expected * children + negatives
        );
    }
}

#[test]
fn kills_while_planning_and_sealing_replay_to_the_source() {
    matrix(
        "kills_while_planning_and_sealing_replay_to_the_source",
        Group::Seal,
        &[
            Job(Shape::File, Action::Move),
            Job(Shape::Folder, Action::Move),
            Job(Shape::FileCase, Action::Move),
        ],
    );
}

#[test]
fn kills_in_the_native_and_case_only_legs_replay_to_one_end() {
    matrix(
        "kills_in_the_native_and_case_only_legs_replay_to_one_end",
        Group::Leg,
        &[
            Job(Shape::File, Action::Move),
            Job(Shape::Folder, Action::Move),
            Job(Shape::FileCase, Action::Move),
            Job(Shape::FolderCase, Action::Move),
        ],
    );
}

#[cfg(unix)]
#[test]
fn kills_in_the_link_leg_replay_to_one_end() {
    matrix(
        "kills_in_the_link_leg_replay_to_one_end",
        Group::Leg,
        &[
            Job(Shape::Link, Action::Move),
            Job(Shape::Spare, Action::Move),
        ],
    );
}

#[test]
fn kills_while_installing_a_file_replay_forward() {
    matrix(
        "kills_while_installing_a_file_replay_forward",
        Group::Install,
        &[
            Job(Shape::File, Action::Move),
            Job(Shape::Aliased, Action::Move),
            Job(Shape::FileCase, Action::Move),
        ],
    );
}

#[test]
fn kills_while_installing_a_folder_replay_forward() {
    matrix(
        "kills_while_installing_a_folder_replay_forward",
        Group::Install,
        &[Job(Shape::Folder, Action::Move)],
    );
}

#[test]
fn kills_at_the_installed_switch_and_after_replay_forward() {
    matrix(
        "kills_at_the_installed_switch_and_after_replay_forward",
        Group::Cleanup,
        &[
            Job(Shape::File, Action::Move),
            Job(Shape::Folder, Action::Move),
        ],
    );
}

#[test]
fn kills_inside_the_recovery_of_private_names_replay_to_one_end() {
    matrix(
        "kills_inside_the_recovery_of_private_names_replay_to_one_end",
        Group::Recovery,
        &[
            Job(Shape::FolderCase, Action::Restore),
            Job(Shape::FileCase, Action::Beside),
            #[cfg(unix)]
            Job(Shape::File, Action::Placeholder),
            #[cfg(unix)]
            Job(Shape::Link, Action::Restore),
            #[cfg(unix)]
            Job(Shape::Link, Action::Duplicate),
            #[cfg(unix)]
            Job(Shape::Link, Action::Debt),
        ],
    );
}

#[test]
fn kills_inside_the_reversal_replay_to_one_end() {
    matrix(
        "kills_inside_the_reversal_replay_to_one_end",
        Group::Recovery,
        &[
            Job(Shape::File, Action::Reverse),
            Job(Shape::Aliased, Action::Reverse),
        ],
    );
}

#[test]
fn kills_in_held_transitions_and_the_prune_replay_to_one_end() {
    matrix(
        "kills_in_held_transitions_and_the_prune_replay_to_one_end",
        Group::Recovery,
        &[
            Job(Shape::FileCase, Action::Release),
            Job(Shape::File, Action::Prune),
        ],
    );
}
