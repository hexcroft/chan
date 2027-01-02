//! chan-workspace: filesystem, search, and graph primitives for chan workspaces.
//!
//! Public surface is path-based, all relative paths POSIX-style ("/" separator)
//! and rooted at a Workspace's `root`. The API is synchronous (no `async fn`,
//! no async runtime); `Library` clones cheaply and `Workspace` is shared as
//! `Arc<Workspace>`, so callers drive it from threads they own.
//!
//! Three top-level handles:
//!
//!   Library: owns the per-machine registry (~/.chan/config.toml) of known
//!   workspaces and resolves OS state/cache locations. Process-wide singleton
//!   in practice; cheap to clone (Arc inside).
//!
//!   Workspace: handle to one registered directory. Exposes filesystem
//!   primitives (read/write/stat/list), search, graph, and watch. Holds a
//!   per-workspace cross-process lock for the index writer.
//!
//!   MiniWorkspace: metadata-free filesystem facade for the standalone Files
//!   surface. Registers nothing and starts no index or graph.
//!
//! What is intentionally NOT here:
//!   - HTTP server, WebSocket transport, frontend bundle. Those live in
//!     `chan-server`.
//!   - LLM/agent code, API key storage. App-level concern.
//!   - Editor preferences (fonts, theme). App-level concern.

// Name a point of a move to the test observers (`move_hooks`), whose error
// is the failure of the step the point stands before. The rooted form names
// the root the point is under and the root-relative path it is about, both
// of which the caller already holds; the other form, for code that holds
// neither, names the point alone. A build without test hooks names the
// point to nobody, expands neither the point nor its argument, and answers
// success.
#[cfg(any(test, feature = "test-hooks"))]
macro_rules! move_point {
    ($point:ident $(($arg:expr))?) => {
        $crate::move_hooks::reach($crate::move_hooks::Point::$point $(($arg))?)
    };
    ($root:expr, $item:expr, $point:ident $(($arg:expr))?) => {
        $crate::move_hooks::reach_at($root, $item, $crate::move_hooks::Point::$point $(($arg))?)
    };
}

#[cfg(not(any(test, feature = "test-hooks")))]
macro_rules! move_point {
    ($point:ident $(($arg:expr))?) => {
        ::std::io::Result::<()>::Ok(())
    };
    ($root:expr, $item:expr, $point:ident $(($arg:expr))?) => {{
        let _ = (&$root, &$item);
        ::std::io::Result::<()>::Ok(())
    }};
}

mod blob;
pub mod bootstrap;
pub mod contacts;
pub mod daemon_lock;
pub mod dashboard;
pub mod draft_files;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod draft_hold;
pub mod draft_store;
pub mod drafts;
pub mod error;
pub(crate) mod fd_budget;
mod file_identity;
pub mod fs_ops;
pub mod graph;
pub mod graph_normalize;
pub mod home_writer_guard;
pub mod index;
pub mod journal_frames;
pub mod library;
pub mod lock;
pub mod markdown;
pub mod metadata_archive;
pub mod mini_workspace;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod move_hooks;
mod move_intent;
#[cfg(test)]
mod move_kill_tests;
mod move_private;
mod move_replay;
mod move_volume;
mod no_replace;
mod paced_lock;
pub mod paths;
pub mod progress;
pub mod registry;
mod report;
pub(crate) mod rooted_fs;
pub mod sidecar_store;
pub mod teams;
// Its only user, the watcher's descriptor tests, builds on these targets.
#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos", target_os = "freebsd")
))]
mod test_gate;
pub mod trash;
pub mod vcs;
pub mod watch;
pub mod workspace;
pub mod workspace_search;

pub use bootstrap::{BootstrapDir, BootstrapFile, BootstrapTree, FileClassWire, SubtreeStats};

pub use chan_report::{
    CocomoModel, CocomoParams, CocomoSummary, FileBucket as ReportFileBucket,
    FileStats as ReportFileStats, LanguageStats as ReportLanguageStats, Report, ReportMeta,
    Scope as ReportScope, Totals as ReportTotals,
};

pub use contacts::{
    Contact, ContactsPlan, EmailAddress, ImportCounts, ImportOpts, ImportOutcome, ImportSummary,
    Organization, PhoneNumber, PlannedContact, ProviderKind,
};
pub use dashboard::{DashboardConfig, ScreensaverTheme};
pub use draft_files::{DraftFiles, DraftLifecycle, DraftPin};
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use draft_store::recovered_original_hooks;
pub use draft_store::{DraftStore, RecoveredDraft, RecoveredPayload, StagedOriginal};
pub use drafts::{DraftInspection, DraftPromoteMode, DraftPromoteReport, DraftRef};
pub use error::{ChanError, Result};
pub use file_identity::{FileJudgment, FileNode, FileNumber, WrittenFile};
pub use fs_ops::{
    classify, classify_path, FileClass, IndexScopeDecision, IndexScopeExclusion, IndexScopePolicy,
    PathClass, PathKind, PathPermission, WalkFilter,
};
pub use graph::{
    ContactNode, Edge, EdgeKind, GraphSnapshot, GraphView, HeadingRow, LinkTarget, LinkTargetKind,
    Mention, NodeKind, Tag,
};
pub use graph_normalize::{
    normalize_graph_edges, resolve_link_target, GraphNormalization, LinkSpellings,
    MentionContactResolution, MentionContactResolver,
};
pub use index::{
    BuildOptions, BuildSummary, Chunking, Hit, IndexConfig, IndexOpenOptions, IndexStats,
    Mode as SearchMode, SearchAggression, SearchBudget, SearchResult, DEFAULT_MODEL,
};
pub use library::{
    settle_nothing, Library, ResetMode, ResetReport, SettleRecords, SweepReport, UnsavedText,
};
pub use metadata_archive::{
    validate_archive_entry_path, ArchiveEntryKind, MetadataArchivePathError, MetadataExportOptions,
    MetadataExportReport, MetadataImportOptions, MetadataImportReport, MetadataManifest,
    MetadataSchema, ScmIdentity,
};
pub use mini_workspace::MiniWorkspace;
pub use move_intent::{
    DoneMapping, HeldDraft, HeldMove, HeldPath, HeldPhase, Landed, MoveIntent, MoveStore,
    OpenIntents, PrivateDebt, PrivateRole,
};
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use move_volume::RawDomain;
pub use move_volume::{MoveArm, MoveClass, MoveWitness};
#[cfg(all(unix, any(test, feature = "test-hooks")))]
#[doc(hidden)]
pub use no_replace::copy_arm_faults;
pub use progress::{
    eta_secs_from, progress_fn, NoProgress, ProgressCallback, ProgressEvent, ProgressStage,
};
pub use registry::{KnownWorkspace, Registry, DEFAULT_INDEX_EXCLUDED_DIRS};
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use rooted_fs::judged_publish_hooks;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use rooted_fs::list_entry_faults;
pub use rooted_fs::loaded_text_sha256;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use rooted_fs::look_hooks;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use rooted_fs::read_counts;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use rooted_fs::staged_copy_hooks;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use rooted_fs::written_look_hooks;
pub use rooted_fs::StagedWrite;
pub use rooted_fs::{
    ColdTextRead, DiskSide, JudgedLook, LargeTextReader, Look, LookedFile, PastSide, ReadSide,
    Reclassified,
};
pub use rooted_fs::{CopyFolder, CopySource, StagedCopy};
pub use rooted_fs::{
    FolderKept, FolderRemoval, MadeFolder, MissingFolders, OpenStage, OwnedFolder,
};
pub use rooted_fs::{Unobserved, Unproved};
pub use sidecar_store::{SidecarListing, SidecarStore};
pub use teams::{Member, Position, TeamConfig};
pub use trash::{TrashEmptyReport, TrashEntry, TRASH_RETENTION_SECS};
pub use vcs::{detect_parent_vcs, detect_workspace_vcs, is_vcs_control_path, VcsKind, VcsParent};
pub use watch::{WatchCallback, WatchEvent, WatchHandle, WatchHealth, WatchHealthState, WatchKind};
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use workspace::promotion_hooks;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use workspace::removal_hooks;
pub use workspace::ReconcileReport;
pub use workspace::{
    semantic_write_budget, AtomicWriteKind, AtomicWriteSink, BoundedFileReader, Committed,
    CopyOutcome, DirEntry, EmptyRemoval, FileStat, ForgetRemoved, ForgetSubtreeOutcome, Forgot,
    ListedFiles, PromotionMode, PromotionPlan, PromotionRefusal, PromotionRetirement, PublishArm,
    Published, PublishedPromotion, RecoveryAction, RecoveryDriver, RecoveryOutcome, RecoveryPass,
    RecoveryStatus, RemovalCheck, RemovalContent, RemovalFailure, RemovalIssued, RemovalMode,
    RemovalPlan, RemovalProgress, RemovalRelease, RemovalReservation, RenameOutcome, RenamePlan,
    RenameReservation, ResolvedLink, RewriteCandidates, RewritePlan, RewritePreview, RewriteStep,
    RewriteTarget, SearchOpts, SettledPromotion, StagedPromotion, StagedRemoval, TextReadEvent,
    TreeEntry, Workspace, WorkspaceGeneration, WorkspacePath, WorkspaceReadiness, WritableFile,
    WriteFailure, BINARY_STREAM_CHUNK_SIZE, TEXT_READ_CHUNK_SIZE, TEXT_WRITE_LIMIT,
};
pub use workspace::{ComposedPlan, RetainedLinks};
pub use workspace::{
    MoveAlias, MoveFault, MoveLeg, MoveManifest, MovePlan, MoveReplay, MoveSource, MovedLineage,
    MovedPart, PartKind, PendingCause, PendingMove, PublishedMove, Relation, RestoredMove,
    SealedMove, SourceEvidence, SourceKind, SourceState, VerifiedPart, VerifiedParts,
};
pub use workspace::{Observed, Proof, PublishedFile};
pub use workspace_search::{
    EffectiveSearchMode, EffectiveWorkspaceTraversal, WorkspaceContentHit, WorkspaceEntityMatch,
    WorkspaceEntityMatchClass, WorkspaceGraphFileClass, WorkspaceGraphNode, WorkspaceRelationship,
    WorkspaceRelationshipKind, WorkspaceSearchDomain, WorkspaceSearchError,
    WorkspaceSearchIdentity, WorkspaceSearchRequest, WorkspaceSearchResult, WorkspaceSearchStatus,
    WorkspaceSearchTruncation, WorkspaceSearchWarning, WorkspaceSelector, WorkspaceSelectorKind,
    WorkspaceTraversalDirection, WorkspaceTraversalProfile,
};

#[cfg(test)]
mod cold_text_tests {
    use super::*;
    use rooted_fs::RootedFs;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, RootedFs) {
        let root = tempfile::tempdir().unwrap();
        let fs = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        (root, fs)
    }

    #[test]
    fn cold_text_refuses_a_directory_as_a_special_file() {
        let (root, fs) = fixture();
        for dir in ["notes", "dir.md"] {
            fs::create_dir(root.path().join(dir)).unwrap();
            let error = fs.read_cold_text(dir).unwrap_err();
            assert!(
                matches!(
                    &error, ChanError::SpecialFile { kind, path }
                    if kind == "directory" && path == std::path::Path::new(dir)
                ),
                "{error:?}"
            );
        }
    }

    #[test]
    fn cold_text_sniffs_a_growing_binary_before_checking_size() {
        let (root, fs) = fixture();
        let file = root.path().join("blob");
        let writer = fs::File::create(&file).unwrap();
        writer.set_len(TEXT_WRITE_LIMIT).unwrap();
        let _hook = look_hooks::before_chunked_read_first_change_time(&file, move || {
            writer.set_len(TEXT_WRITE_LIMIT + 1)
        });
        let error = fs.read_cold_text("blob").unwrap_err();
        assert!(matches!(error, ChanError::NotEditableText(_)), "{error:?}");
        assert_eq!(fs::metadata(file).unwrap().len(), TEXT_WRITE_LIMIT + 1);
    }

    #[cfg(unix)]
    #[test]
    fn cold_text_rejects_an_in_place_rewrite_with_restored_mtime() {
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;

        let (root, fs) = fixture();
        let file = root.path().join("note.md");
        fs::write(&file, b"before").unwrap();
        let before = fs::metadata(&file).unwrap();
        let modified = before.modified().unwrap();
        let target = file.clone();
        let _hook = look_hooks::before_chunked_read_first_change_time(&file, move || {
            crate::workspace::wait_until_writes_are_stamped_after(&target);
            let mut writer = fs::File::options().write(true).open(target)?;
            writer.write_all(b"BEFORE")?;
            writer.set_modified(modified)
        });

        let result = fs.read_cold_text("note.md");
        let after = fs::metadata(&file).unwrap();
        assert_eq!(fs::read(file).unwrap(), b"BEFORE");
        assert_eq!((after.len(), after.modified().unwrap()), (6, modified));
        assert_ne!(
            (after.ctime(), after.ctime_nsec()),
            (before.ctime(), before.ctime_nsec())
        );
        assert!(
            matches!(
                &result, Err(ChanError::Io(message)) if message.contains("written while it was read")
            ),
            "{result:?}"
        );
    }

    #[test]
    fn cold_text_buffers_through_the_limit_and_preserves_raw_bytes() {
        let (root, fs) = fixture();
        let mut bytes = vec![b'a'; TEXT_WRITE_LIMIT as usize];
        bytes[..5].copy_from_slice(b"a\r\nb\r");
        bytes[fs_ops::TEXT_SNIFF_BYTES] = 0;
        fs::write(root.path().join("app.service"), &bytes).unwrap();
        let ColdTextRead::Buffered { content, stat } = fs.read_cold_text("app.service").unwrap()
        else {
            panic!("file at the limit was not buffered");
        };
        assert_eq!(stat.size, TEXT_WRITE_LIMIT);
        assert_eq!(content.as_bytes(), bytes);
    }

    #[test]
    fn cold_text_distinguishes_binary_from_invalid_utf8_beyond_the_sniff() {
        let (root, fs) = fixture();
        let file = root.path().join("blob");
        fs::write(&file, b"abc\0").unwrap();
        assert!(matches!(
            fs.read_cold_text("blob"),
            Err(ChanError::NotEditableText(_))
        ));
        let mut bytes = vec![b'a'; fs_ops::TEXT_SNIFF_BYTES];
        bytes.push(0xc3);
        fs::write(&file, bytes).unwrap();
        assert!(matches!(fs.read_cold_text("blob"), Err(ChanError::Io(_))));

        fs::File::create(file)
            .unwrap()
            .set_len(TEXT_WRITE_LIMIT + 1)
            .unwrap();
        let ColdTextRead::Large(reader) = fs.read_cold_text("blob").unwrap() else {
            panic!("large file was buffered");
        };
        assert!(matches!(
            reader.stream(|_| panic!("binary emitted text metadata")),
            Err(ChanError::NotEditableText(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn cold_text_sniffs_and_reads_the_original_handle_after_replacement() {
        let (root, fs) = fixture();
        let file = root.path().join("app.service");
        fs::write(&file, "original").unwrap();
        let fresh = root.path().join("replacement");
        fs::write(&fresh, b"\0").unwrap();
        let target = file.clone();
        let _hook = look_hooks::before_chunked_read_first_change_time(&file, move || {
            fs::rename(fresh, target)
        });
        let ColdTextRead::Buffered { content, stat } = fs.read_cold_text("app.service").unwrap()
        else {
            panic!("small file was not buffered");
        };
        assert_eq!(fs::read(file).unwrap(), b"\0");
        assert_eq!(content, "original");
        assert_eq!(stat.size, 8);
    }

    #[test]
    fn cold_text_rejects_short_reads_overruns_and_change_time_errors() {
        let (root, fs) = fixture();
        let file = root.path().join("note.md");
        for (start, end, expected) in [(3, 1, "cut short"), (0, 1, "exceeded")] {
            let writer = fs::File::create(&file).unwrap();
            writer.set_len(start).unwrap();
            let _hook = look_hooks::before_chunked_read_first_change_time(&file, move || {
                writer.set_len(end)
            });
            assert!(fs
                .read_cold_text("note.md")
                .unwrap_err()
                .to_string()
                .contains(expected));
        }
        let _hook = look_hooks::before_chunked_read_second_change_time(&file, || {
            Err(std::io::Error::other("change time unavailable"))
        });
        assert!(fs
            .read_cold_text("note.md")
            .unwrap_err()
            .to_string()
            .contains("change time unavailable"));
    }

    #[cfg(unix)]
    #[test]
    fn cold_large_text_keeps_the_open_handle_and_joins_split_characters() {
        let (root, fs) = fixture();
        let file = root.path().join("app.service");
        let mut bytes = vec![b'x'; TEXT_WRITE_LIMIT as usize + 1];
        for split in [fs_ops::TEXT_SNIFF_BYTES, TEXT_READ_CHUNK_SIZE] {
            bytes[split - 1..=split].copy_from_slice("\u{e9}".as_bytes());
        }
        fs::write(&file, &bytes).unwrap();
        let ColdTextRead::Large(mut reader) = fs.read_cold_text("app.service").unwrap() else {
            panic!("large file was buffered");
        };
        fs::remove_file(&file).unwrap();
        fs::write(&file, b"\0").unwrap();
        let first = reader.text_stat().unwrap().clone();
        let mut streamed = String::new();
        let mut meta = None;
        let mut done = false;
        reader
            .stream(|event| {
                assert!(!done);
                match event {
                    TextReadEvent::Meta(stat) => assert!(meta.replace(stat.clone()).is_none()),
                    TextReadEvent::Chunk(text) => {
                        assert_eq!(meta.as_ref(), Some(&first));
                        streamed.push_str(text);
                    }
                    TextReadEvent::Done => done = true,
                }
                true
            })
            .unwrap();
        assert!(done);
        assert_eq!(first.size, bytes.len() as u64);
        assert_eq!(streamed.as_bytes(), bytes);
    }

    /// A page cut from a large file's admitted handle reads that file
    /// wherever its name went: another file renamed over the name meanwhile
    /// changes nothing. The page is the bounded read's of the same bytes,
    /// read at its own offset though the text sniff already took the first
    /// bytes, and an offset inside a character answers the bounded read's
    /// error.
    #[test]
    fn cold_large_text_pages_the_admitted_handle_after_the_name_is_renamed_over() {
        const PAGE: usize = 4096;
        let (root, fs) = fixture();
        let mut bytes = Vec::new();
        let mut line = 0;
        while bytes.len() as u64 <= TEXT_WRITE_LIMIT {
            bytes.extend_from_slice(format!("{line:09}\n").as_bytes());
            line += 1;
        }
        let inside = bytes.len() - 1_000;
        bytes[inside - 1..=inside].copy_from_slice("\u{e9}".as_bytes());
        let offset = TEXT_WRITE_LIMIT / 2 + 7;
        for name in ["app.service", "copy.service"] {
            fs::write(root.path().join(name), &bytes).unwrap();
        }
        let ColdTextRead::Large(reader) = fs.read_cold_text("app.service").unwrap() else {
            panic!("large file was buffered");
        };
        let replacement = root.path().join("replacement");
        fs::write(&replacement, "replacement\n").unwrap();
        fs::rename(&replacement, root.path().join("app.service")).unwrap();
        let (page, stat) = reader.read_bounded_from(PAGE, offset).unwrap();
        let start = offset as usize;
        assert_eq!(
            (page.as_bytes(), stat.size),
            (&bytes[start..start - 3 + PAGE], bytes.len() as u64)
        );
        let (bounded, bounded_stat) = fs
            .read_text_with_stat_bounded_from("copy.service", PAGE, offset)
            .unwrap();
        assert_eq!((page, stat.size), (bounded, bounded_stat.size));

        let ColdTextRead::Large(reader) = fs.read_cold_text("copy.service").unwrap() else {
            panic!("large file was buffered");
        };
        let error = reader
            .read_bounded_from(PAGE, inside as u64)
            .unwrap_err()
            .to_string();
        assert!(error.contains("falls inside a UTF-8 character"), "{error}");
        assert_eq!(
            error,
            fs.read_text_with_stat_bounded_from("copy.service", PAGE, inside as u64)
                .unwrap_err()
                .to_string()
        );
    }

    #[test]
    fn cold_large_text_does_not_finish_a_truncated_stream() {
        let (root, fs) = fixture();
        let file = fs::File::create(root.path().join("note.md")).unwrap();
        file.set_len(TEXT_WRITE_LIMIT + 1).unwrap();
        let ColdTextRead::Large(reader) = fs.read_cold_text("note.md").unwrap() else {
            panic!("large file was buffered");
        };
        let mut meta = false;
        let result = reader.stream(|event| {
            match event {
                TextReadEvent::Meta(_) => {
                    meta = true;
                    file.set_len(1).unwrap();
                }
                TextReadEvent::Chunk(_) => {}
                TextReadEvent::Done => panic!("truncated stream finished"),
            }
            true
        });
        assert!(meta && result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn writable_hint_checks_target_and_parent_without_a_probe() {
        use std::os::unix::fs::PermissionsExt;
        let (root, fs) = fixture();
        let dir = root.path().join("docs");
        let file = dir.join("note.md");
        fs::create_dir(&dir).unwrap();
        fs::write(&file, "hello").unwrap();
        // A create followed by unlink changes the directory's mtime even
        // though no entry survives. The actual preflight is a control.
        let folder = fs::File::open(&dir).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        folder.set_modified(old).unwrap();
        let modified = || folder.metadata().unwrap().modified().unwrap();
        fs.writable_hint("docs/note.md").unwrap();
        assert!(fs.writable_hint("docs/missing/child.md").is_err());
        assert!(!dir.join("missing").exists());
        assert_eq!(modified(), old);
        fs.ensure_writable("docs/note.md").unwrap();
        assert_ne!(modified(), old);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(fs.writable_hint("docs/note.md").is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let hint = fs.writable_hint("docs/note.md");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(hint.is_err());
    }
}
