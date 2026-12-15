# chan-workspace design

`chan-workspace` is the core of chan's workspace layer: a sandboxed filesystem over a directory, the per-machine registry of workspaces, and the state chan derives from a workspace (search index, link graph, code report, trash, drafts, session blobs) kept under the chan home. Everything above it, the library, the server, the CLI, the desktop app and the MCP tool sandbox, reaches user content through this crate and nothing else. It owns no HTTP serving or frontend, and its API is synchronous, so each embedder drives it from threads it owns. Its optional embedding model downloader is a private blocking HTTP client.

## What it is and where it sits

chan turns any directory into a workspace. The directory stays the user's: chan writes nothing inside it except the files the user edits and requires no manifest, hidden directory or layout. Everything chan computes about the directory lives under the chan home, keyed by the workspace, and is regenerable from the directory's content.

The crate sits at the bottom of the stack. `chan-library` composes workspaces and terminals into a host, `chan-server` wraps a workspace in routes, and `chan`, `chan-desktop` and `chan-llm` drive the same handles. `chan-report`, the per-file language and line counter the report subsystem wraps, is the one crate below it. The dependency direction is a hard line: nothing library-shaped (windows, sessions, tenants) belongs here, and nothing here reimplements what a consumer owns.

In scope: filesystem primitives rooted at a directory; the registry and the machine-wide indexing policy in the chan home's `config.toml`; the per-workspace index, graph, report, trash, drafts and session blobs, with the per-file index and forget operations that keep them current; the watcher; the writer lock; and the smaller services the CLI and server need (metadata archives, contact import, a bootstrap snapshot, VCS detection). Out of scope: HTTP, the frontend and the live indexer that drives those operations from the watcher (`chan-server`), agents and MCP (`chan-llm`), editor preferences, authentication and multi-user state (the gateway), and cross-workspace linking. A workspace is one directory; nothing here reaches across two.

## Architecture

```mermaid
flowchart TB
  Lib["Library: registry, claims, chan home"] --> WS["Workspace: one registered directory, writer-locked"]
  Core["RootedFs: cap-std root, canonical identity, atomic writes"]
  WS --> Core
  Mini["MiniWorkspace: standalone Files over the machine"] --> Core
  Side["SidecarStore: chan's own records under the sidecar"] --> Core
  subgraph Derived["Derived state under the chan home"]
    Search["Search: tantivy BM25 plus optional embeddings"]
    Graph["Graph: sqlite links, tags, mentions, headings, contacts"]
    Report["Report: chan-report index, JSONL"]
    Trash["Trash and drafts"]
  end
  WS --> Search
  WS --> Graph
  WS --> Report
  WS --> Trash
  WS --> Watch["Watch: notify or kqueue, scope-filtered"]
  Watch -. events .-> Indexer["chan-server's indexer: debounced index_file, forget_file, reconcile"]
  Watch -. events .-> Report
  Indexer -. writes .-> Search
  Indexer -. writes .-> Graph
```

*Three public facades share one crate-private capability core; only `Workspace` carries derived state and the writer lock.*

`Library` is the per-machine handle an app constructs at startup and keeps alive; it owns the registry and the chan home and opens workspaces. `Workspace` is one registered directory, shared as `Arc<Workspace>`, holding the writer lock for its lifetime. `MiniWorkspace` and `SidecarStore` are the other two faces of the same core.

## The facades and the capability core

Every user-path operation runs inside `RootedFs`, a crate-private value holding the root, its canonical form and identity, a cap-std `Dir` handle opened at the root, and the byte ceiling for opaque writes. cap-std opens each component beneath the handle and refuses to leave it, so a symlink swapped in between validation and open cannot escape. The sandbox check, the regular-file gate, the atomic writer, the bounded reader and the rename and copy primitives are implemented once, here.

`Workspace` is the facade for a registered directory. It adds the registry row and metadata key, the writer lock, the index, the graph, the report, the trash, drafts, sessions and the watcher; its remove is a soft delete, its rename rewrites Markdown links, and its writes feed the index and the graph. Its `remove_if_empty` soft-deletes a file only while it is empty, judged by the file it takes rather than by its look at the path: an empty file is moved aside first (`move_aside`, see Publishing and moving without replacing) to a private temporary name in its folder (one nothing lists or indexes, and whose departure the watcher reports as the file leaving), and judged by its own handle there. Still empty, it goes to the trash under its name; filled after the look, in place or by a new file put at the path, it goes back to its name, or beside it under the first free `<stem> copy<ext>` name when another file took the name meanwhile, keeping its inode (`publish_inode`). A program that holds the file open from before the move and writes after the moved file's look sends that text to the trash with the file. The caller's step runs before a file goes back to its name or beside it, so a caller that noted the removal for the watcher withdraws that note before the return.

`MiniWorkspace` is the metadata-free facade behind the standalone Files window, the terminal window with no workspace behind it. It opens a capability root (normally the machine's own root) with a protected start directory, registers nothing, takes no lock, starts no indexer and opens no graph. Because it serves the whole machine its dialect is stricter: paths are UTF-8, POSIX-relative and never absolute; the root and the start directory cannot be deleted or moved; deletion reaches only regular files and empty directories; symlinks are inert everywhere, listed but refused by every read, write, copy, move and delete; and moves and copies never clobber. A write through it is an external write to any `Workspace` covering the same file.

`SidecarStore` is the same core opened at one directory of a workspace's sidecar, for records chan keeps about the workspace rather than in it (chan-server's editor recovery records). A record gets the same bounded reader and atomic writer as a user file and cannot leave the store, without passing through the facade that serves the user's tree. The store also lists its records, at any depth, regular files only, never following a symlink and skipping names that are not UTF-8 (no record is named so) and the writer's temporaries, and skipping and logging a directory under the listed one that cannot be listed, a directory whose listing skipped an entry it could not read (an entry error, a type it could not read), the listed one included, and an entry that cannot be looked at, so one unreadable corner costs only its own records, and naming each in the listing beside the records, a directory with a trailing `/`, so a caller can tell a store it saw whole from one that may hold records it did not see. It removes one, syncing its directory: a record already gone is removed, and anything but a regular file is refused and left. It moves one to a name nothing holds, creating its directories and syncing both, never replacing an entry at that name, so a layer can set a record aside without losing either. A layer that keeps a record only while its state is unsaved can therefore drop it once saved, and find at the next open every record a previous process left. `SidecarStore::open_existing` opens a store to read it without creating its directory, for a layer that must look at a workspace's records without opening the workspace.

The invariant the facades exist for: no code in chan touches user content with `std::fs` directly; it goes through a facade, and the tenant a window was built with decides which facade it gets, never the caller. One core under all three means a guard added to the core cannot be missing from any of them.

## Paths, the sandbox and file classes

The API speaks one path form: workspace-rooted, POSIX, no leading slash, no `..`. The same spelling keys the graph, the index, the report, the watcher's events and the MCP tools, so a name found by one subsystem is found by every other. Markdown bodies keep hrefs in the form the renderer expects; the normalizer in "Link resolution" bridges the two and the on-disk text is never rewritten.

Resolution is lexical first (`..`, absolute paths and Windows prefixes are rejected), then canonical: the deepest existing ancestor must still resolve under the canonical root, which catches a mid-path symlink pointing outside. Three rules keep the layer from hanging on, following or mutating a non-regular file:

- A symlink as the final component is refused by every content read and write: an atomic rename would replace the link with a file and break the user's alias, and a read would traverse off the root.
- FIFOs, sockets and devices are refused by an `lstat`-based gate, never `stat`, so a target cannot hide behind a link; opening a FIFO blocks and opening a device never returns.
- Walks never follow symlinks and stay on the root's filesystem, so loops cannot occur and a workspace spanning onto a network mount does not drag the indexer into it.

Every file has one class from `fs_ops::classify`, a pure function of the path that consumers switch on instead of re-deriving extension rules:

| Class        | Members                           | Treatment                |
|--------------|-----------------------------------|--------------------------|
| EditableText | .md, .txt                         | text I/O, indexed, graph |
| Text         | source, config, script, basenames | text I/O, not indexed    |
| Image        | png jpg gif webp svg avif bmp     | bytes; embeds link to it |
| Pdf          | .pdf                              | bytes; dedicated viewer  |
| Other        | everything else                   | bytes; listed, trashable |

Two gates sit on this axis. The editor gate decides what `read_text` and `write_text` accept: EditableText and Text by extension, plus a content sniff of the first bytes for paths the classifier does not know, which lets the editor open `.zshrc` or a `Kconfig`; the classifier stays I/O-free so index walks never pay the sniff. The indexer gate is narrower: only EditableText is indexed and parsed, because `#include` in a source file read as a `#tag` would pollute the graph, and within it `#tag` and `@@mention` extraction is Markdown-only. Byte reads and writes route around both gates.

## Writes

chan's atomic writers stage bytes in a temporary in the target's directory, sync it, rename it over the target and, on Unix, sync the directory (the model cache's `refs/main` skips that last sync). `RootedFs`, which writes workspace content, and `fs_ops::atomic_write`, which writes chan's own files, name the temporary `.chan-write-...`; a create writes its temporary the same way and takes the name only where nothing has it (below). An overwrite keeps the old file's Unix mode and extended attributes: `RootedFs` sets them on the temporary before the rename, `fs_ops::atomic_write` on the target after it. Directory listings, recursive listings, scoped walks, directory copies and the watcher exclude `.chan-write-...` names, so a crash leaves at most a stray temporary, never a half-written file, except where the limits under Publishing and moving without replacing say otherwise. `chan-server`'s `atomic_file` and the model cache's `refs/main`, both outside any workspace, use `tempfile`'s `.tmp*` names. A rename over a file another process holds open succeeds on Windows only when that handle shares delete and the filesystem supports the POSIX-style rename.

`write_atomic_stream` is the canonical progressive path and the other write methods delegate to it: the caller feeds chunks into a sink that enforces the budget and validates UTF-8 as it goes, and the workspace commits only after the feed returns cleanly; any error, cancellation or panic drops the temporary and leaves the target as it was. `stage_atomic_stream` and `commit_staged` are the same write in two steps, for a caller that must do something between the body and the rename on another thread (chan-server's disk-path write takes a lock there that it may not wait for on the thread that streamed the body): the staged write (`StagedWrite`) owns its temporary and the handle of the directory it was made in, and its commit renames it there only while that directory is the one the path names now, under the capability root at the commit (one device and inode, or on Windows one volume and file index): a directory renamed aside, replaced (by another directory or by a file) or moved out of the root since the body was staged publishes nothing, there or at the path, and the commit answers the write conflict with the time of the file at the path now. The commit also reads the target's mode and extended attributes for the temporary then, from the file it replaces, so a change to them while the body streamed is kept. `staged_folder_is_named` asks the commit's question about the folder by a look that makes no folder, for a caller that would make the path's folders before the commit (a writability preflight): a write whose folder moved away is refused without a folder being made at its path. `writable_target` is the preflight's judgment of the target alone (a writable regular file, a special or read-only one refused, none where nothing is, a folder on the way missing or a file included), by a look that makes nothing, for a caller that judges a write before its commit: a write it refuses leaves no folder behind. Dropping it unpublished removes the temporary where it is. The gates, the budget, the UTF-8 policy and the root-loss answer are the one-step write's. `commit_staged_create_only`, and `write_atomic_stream_create_only` on the draft facade, publish a write the caller judged create-only only where nothing has the name (`no_replace::publish`, below), so a file another program put at the path after the caller's look keeps its name, and the write is the write conflict naming that file's time.

A create replaces nothing. `create_file` (empty or with text), `create_bytes`, `create_dir_new`, `create_atomic_stream` and the staged pair `stage_create_stream` and `commit_staged_create_new` take their name only where nothing has it, and answer `PathAlreadyExists` for an entry of any kind there (a file, a read-only file, a directory, a symlink, a special file), never a special-file or read-only error: each looks first (`ensure_creatable` is the streamed creates' preflight) and then takes the name by a call that refuses an existing entry, so an entry that appears after the look is kept and the answer is the same. A file with content is written and synced in a temporary beside the target and published by `no_replace::publish` (`Publication::CreateNew`), so a reader sees no file or all of it (the copy arm below excepted); an empty `create_file` is one exclusive create; `create_dir_new` makes the folders above the leaf and then the leaf alone by an exclusive `mkdir`, so a directory another writer made is never adopted, and a folder on the way that cannot be made is that error, never `PathAlreadyExists`. A create reads no mode or extended attribute from what is at the name, and its budget is a new file's. The conditional create-only write (`commit_staged_create_only`, `write_atomic_stream_create_only`, `write_text_if_unchanged` without a token) publishes the same way (`Publication::CreateOnly`) and keeps `WriteConflict` for a taken name.

A replace that streams its body before it publishes can name the file it replaces. `judge_file` takes a `FileJudgment` before the body streams: one open of the name through its opened parent that follows no symlink and does not block on a special file (`O_PATH` on Linux and Android, a non-blocking read-only open on other Unix, a metadata-only handle that shares everything on Windows), with the identity read from that handle: device and inode (volume and file index on Windows), length and modification time. The judgment keeps the handle, so the inode cannot be freed and given to another file while the body streams. A symlink or special file is `SpecialFile`, a directory is `not a file`, a missing file is `NotFound`, and a file this process cannot open cannot be judged. `commit_staged_judged`, and the one-call `write_atomic_stream_judged`, look at the name again after the body is synced and replace only while it still holds the judged file, unwritten: the same file, length and modification time. Anything else there (another file renamed in, the file written or removed, a symlink or a directory) is kept, the temporary is removed and the write is `WriteConflict` naming the time of the regular file at the path, if one is. That last look and the replacing rename are two adjacent calls, and a rewrite in place that keeps the length and puts the modification time back is not seen.

Two budgets bound a write. New editable text is capped at `TEXT_WRITE_LIMIT` (2 MiB): notes are human-authored, and anything larger is a bug, a mislabelled binary or a runaway tool. Opaque bytes are bounded by the transfer ceiling in the registry's `[transfer]` table, captured once when the `Library` opens and reported to clients as one value. Both apply the same rule to a file already over budget: the budget rises to its existing size, so a large file stays editable without being allowed to grow.

The editor's optimistic concurrency is `read_text_with_stat` and `write_text_if_unchanged`. The chunked form of that read (`read_text_with_stat_chunked`, behind the server's text stream and its judgment of a write) streams the text after the open handle's stat to the end of the file, and ends in `Done` only over the file that stat announced: a read that got fewer bytes than the stat's size, or whose handle's size or modification time at its end differs from the stat's, or its change time does while the file still has a name (a file truncated, appended to or written again in place while it was read, its modification time put back or not), ends in an error after the chunks it streamed, so no caller takes a part of the file, or a text spliced from two versions of it, for the file. The change time is the inode's `ctime` on Unix, which the system moves on every change to the file and a program cannot set back, and the handle's `ChangeTime` on Windows; where the platform or the handle reports none, the size and the modification time decide alone, and a rewrite in place that keeps the size and puts the modification time back is not seen there. A file still has a name while its link count is above zero on Unix, and on Windows while it is not marked for deletion and its standard information counts a link (a file it cannot tell about counts as named). A file with no link left at the end, replaced by a rename or removed while it was read (its last link's going moves its change time), reads whole: the handle read one version of it to the end. What that leaves unseen is a file both rewritten in place, its size and modification time put back, and replaced or removed during the same read. A file being written while it is read fails each read until it is quiet. A kernel pseudo-file whose stat does not move (procfs reports a size of 0) ends in `Done` over everything it read; one that reports more than it holds (sysfs reports 4096), or a file on a mount whose cached size overstates it, reads short with its stat unchanged and fails. The token is the nanosecond mtime; because a timestamp does not advance on every write, the save may also carry a hash of the text the writer loaded, compared with the file's current bytes before writing. A mismatch answers `WriteConflict`, and what to keep is the caller's choice: the editor asks the person to reload or overwrite. This crate owns that conditional replacement and nothing above it: the order and acknowledgement of live edits, and the recovery records, belong to chan-server's document sessions. A write that expects no file (no token) creates one only where none is, by the create-only publication above, so a file another program put at the path after the write's look keeps its name, and the write is the write conflict naming that file's time. Plain `write_text` remains for the crate's own helpers, imports and tool calls where last write wins is the intent.

Reads are bounded the same way: a bounded read freezes its byte window from the open handle's stat and streams chunks on the caller's thread, so growth after open is excluded and a shrink mid-stream is an error rather than a short success. Renames and copies refuse an occupied destination and a destination inside the source, and commit without replacing (a copy is built in a private stage and published, a rename moves the live entry, both below), so an entry created after the check is kept and the operation is `PathAlreadyExists`; renaming EditableText rewrites the links in other notes that point at the old path. `remove` is a soft delete into the trash, so recursive directory removal is allowed: the restore path is the guard against an accidental recursive delete.

### Publishing and moving without replacing

Checking that a name is free and then calling rename(2) loses to a writer that creates the name in between, because rename replaces a file or an empty directory. Every arm of `no_replace` ends in a call the OS refuses when the destination exists, so a lost race is `AlreadyExists` and the other writer's entry is kept. It has two jobs, kept apart because what is safe for one loses data in the other:

- `publish` (and `publish_tracked`, which also answers what it placed) names a private stage: an entry this process made under a reserved name no other writer knows, a temporary from an exclusive create or a stage directory from an exclusive `mkdir`, with what was written inside it. Nothing else can be writing it, so it may be linked and unlinked, or copied.
- `move_entry` renames a live entry, one another writer may be replacing or writing. It moves the entry itself, never a copy, and never unlinks a name it has not first taken to a private one; `move_aside` takes a live regular file to a fresh private name in its own folder the same way.

`publish_inode` is the narrow third: an entry under a private name that programs may still hold open (a file the conditional delete moved aside, a refused move's source) gets a name by the native call or by a link and an unlink, keeping its inode, never by a copy; a symlink the filesystem will not link is made again from its target.

The native arm is one call: `renameat2(RENAME_NOREPLACE)` on Linux and Android, `renameatx_np(RENAME_EXCL)` on macOS and iOS, and `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` on Windows, which has no other arm. Where the kernel or the filesystem lacks the flag (`EINVAL`, `ENOTSUP`, `EOPNOTSUPP`, or `ENOSYS` from a kernel before 3.15 or a seccomp filter), and always on FreeBSD and every other Unix, whose rename(2) has no such flag, the fallback runs, by job:

- Publishing a file: `linkat` to the destination, then `unlinkat` of the stage name. Where the filesystem has no hard links, an exclusive create of the destination, owner-only until written, into which the stage is copied, only while the stage name still holds the file its maker made.
- Publishing a directory: an exclusive `mkdir` of the destination, then each staged directory by an exclusive `mkdir` with its staged mode and each staged file as above, inside it; what is left of the stage is removed once all is placed, and a failed install takes back what it placed (below).
- Moving a regular file: the source is first linked under a private name in the folder it is going to, and that link removed, a probe that refuses a file which cannot be linked before anything moves; the file is then renamed onto a private empty file made for it in its own folder, which the kernel refuses for a directory and which only one of two concurrent movers can win, then linked to the destination, and its private name removed.
- Moving a directory: a directory cannot be linked, so this is a check and a plain rename under one process-wide lock, with the source named `leaf/` so the kernel refuses a source that stopped being a directory; rename(2) refuses a directory renamed onto a file or a non-empty directory, so no file is replaced. The lock spans every root, because a `Workspace` and a `MiniWorkspace` can cover the same directory.

`RootedFs` owns the way back. A move refused after its source was detached (its destination taken between the look and the link, for instance, or a symlink or special file found under the private name) puts the source back with `publish_inode` at its name, or, when another entry took that name meanwhile, under the first free `<stem> copy<ext>` name beside it, which the refusal names; a put-back that fails leaves the source under the private name and the error says which.

A publication that is one step of a larger operation records what it exposed, so the operation can be undone without touching anything else: `publish_tracked` answers a `Placed`, which lists each file and directory the publication put under a visible name with the identity it had there (`file_identity`), a directory's device and inode, a file's with its length, modification time and change time. A file's identity is read after the last call of the publication that moves its change time: in one look right after the rename or link that placed it, kept only while that entry is still the staged file unwritten; on the copy arm, from the copy's handle after its mode and its sync; in a directory installed child by child, after the child's stage name is unlinked. A directory renamed whole by the native call keeps the identities its stage was read with. `Placed::withdraw` takes back exactly that, deepest first and never as a subtree: a file only while its name holds the file placed with all three marks unchanged, which is then moved to a private name, judged once more and removed; a directory only while it is the directory made and `rmdir` finds it empty. Everything else stays and is named in a warning: an entry another writer put at a placed name, a placed file written since, a placed directory that holds another writer's entry, and an entry that took a placed file's name between the look and the move aside, which goes back to that name, or beside it under a `<stem> copy<ext>` name, by `publish_inode`.

What the fallback leaves open:

- Inside a directory move's window, an empty directory a writer outside chan makes at the destination is replaced.
- Inside that window, a source such a writer swaps for a symlink to a directory may be followed, on a platform that resolves `name/` through the link.
- A regular-file move, like the conditional delete's move aside, is refused with nothing moved (`NoReplaceUnsupported`) where the filesystem has neither the native call nor hard links, or where this process may not link that file (`EPERM`, as `protected_hardlinks` answers for a file the caller neither owns nor can write).
- A crash between a file move's detach and its link leaves the file under a hidden `.chan-write-` name in its folder, which chan's listings skip and nothing sweeps.
- A destination taken after a file move's look leaves the source absent from its name for an instant, between the detach and the put-back.
- The copy arm lets a reader see a prefix of the file while it is copied, a crash leaves a partial file at the destination with the whole content still in the stage, and a failed copy removes its partial file only while the name still holds it, by a look and an unlink that are two adjacent calls.
- A directory installed child by child can be listed before its last file.
- Without hard links as well as the native call, a file another writer swaps in for a placed file during a withdrawal stays under a hidden name, with a warning.
- A withdrawal's first look compares the change time, but its last judgment, after the move aside that changes it, compares the file, its length and its modification time, so an in-place write between those two adjacent calls that keeps both is not seen and the file is removed.

## State placement

The chan home is `~/.chan`, or the directory `CHAN_HOME` names in its place; when no home directory resolves, a fallback chain that cannot fail picks a per-user directory and logs the choice. Everything per workspace lives under `workspaces/<metadata_key>/`:

```text
~/.chan/
  config.toml                 registry, index_excluded_dirs, [transfer]
  workspaces/<metadata_key>/
    index/                    tantivy segments, index config, embeddings/ shards
    graph/graph.sqlite        the link graph
    graph/                    rebuild.inprogress, pending_writes.json, rename log
    report/report.jsonl       the code report
    dashboard.toml            per-workspace toggles: semantic, reports, screensaver
    sessions/                 opaque host blobs (window and session state)
    editor-sessions/          chan-server's editor recovery records (SidecarStore)
    Drafts/  drafts-trash/  drafts-staging/
    trash/                    soft-deleted files
    locks/                    the writer lock and its holder record
    tokens/                   chan-server's bearer token (allocated here, not read)
```

The metadata key is a readable slug of the canonical root plus the first eight hex digits of the sha256 of that path. It is assigned at first registration and preserved by `Library::move_workspace`, so moving a directory is a registry-only change and every sidecar follows with no file motion. Registering the same path again is idempotent, and a path forgotten and registered again derives the same key, which is why unregistering wipes the sidecar.

`reset_workspace` wipes the regenerable state (index, graph, sessions, tokens, report) and keeps the row, the trash, drafts and recovery records; `ResetMode::Everything` and `unregister_workspace` also drop the row and remove drafts and recovery records. The trash is user data, owned by the user even after the workspace is forgotten, so no reset touches it, and `sweep_orphans` reclaims unregistered sidecar keys only when they hold no recovery records or drafts. The embedding model is not workspace state: it lives in a per-machine cache under the OS cache directory.

A recovery record is the editor's copy of text that may be in no file, and a draft holds text that is in no file at all, so no forget goes ahead over either unless its caller says the person accepts losing that text. Every removal of a row's records and drafts comes to one wipe, the forget's unregister by any route (`unregister_workspace`, `unregister_workspace_row`, a claim's `unregister`, each taking an `UnsavedText` and a `SettleRecords` step) and an Everything reset. Under the row's writer lock, for that row's metadata key and before anything is wiped, a forget with `UnsavedText::Refuse` first runs its caller's settle step on the recovery store, which removes the records that hold nothing a file lacks (chan-server's `settle_recovery_records` removes the clean and removed records and the skipped markers an older release left, which no open has swept since), and then refuses with `ChanError::UnsavedRecoveryText` while the row's recovery store holds any record, in use (`v1/`) or set aside (`unusable/`), or a part of the store cannot be read, or while the row's drafts directory holds a draft that holds text (a directory in `Drafts/` with a file that has a byte, at any depth, other than its lifetime marker) or cannot be read (`sidecar_store::refuse_over_unsaved_text`, `drafts_holding_text`): the error names the store's directory, the records and the unreadable parts, relative to it, the drafts directory and the drafts by name, says to fix the permissions of a part it cannot read, and the row, its state, its records and its drafts stay. An Everything reset, which never discards, refuses over the records and the drafts the same way. A draft that holds no text, a directory with no file or with only its marker and empty files, refuses neither. The check is format-free: chan-workspace owns where records and drafts are (`sidecar_store::RECOVERY_RECORDS`, `RECOVERY_SET_ASIDE`, `Drafts/`) and never reads a record or a draft, a draft being judged by its files' sizes alone, so whatever the editor can or cannot make of one keeps it, the writer's temporaries are not records, and what a record holds is the settle step's to judge; a caller with no such step passes `settle_nothing`, and its forget refuses over settled records too. Because it runs under the writer lock, a record or a draft written by any process that held the workspace before, a host's own close of the workspace included, is seen. `UnsavedText::Discard` wipes the records and the drafts with the rest. A caller that removes the metadata directory itself after the unregister (the CLI's forget, which drops the trash and the lock directory too) does so with the writer lock let go, so it deletes no file under the recovery store: it removes that store's directories bottom up, each only once empty, which keeps a record written since, the directories that hold it and the metadata directory.

## The registry, the library and claims

`Library::open` reads the default registry under the chan home; `Library::open_at` takes an explicit config path and places sidecars beside it, so an explicitly located library never falls back to the ambient home. Each row stores the canonical root, the metadata key, an optional display name and timestamps, and one directory has one row.

A `Library` keeps an in-process ledger of exclusive claims and shared uses on rows, so a registration, open, move, reset or unregister in one process cannot race another on the same workspace; a conflict answers `WorkspaceAlreadyOpen`. The ledger is never persisted; the cross-process guard is the writer lock. The registry mutex is never held across a filesystem call on a workspace root, so a hung network root cannot block the registry for every other workspace. Opening a workspace also takes a process-wide file-descriptor permit, answering `WorkspaceFdPressure` at capacity: the crate runs inside the editor process, where a low `nofile` limit plus a sqlite pool and tantivy's fan-out can exhaust the table on a large workspace, and the same budget paces the index workers.

## The writer lock

One process holds a workspace's writer lock for the lifetime of its `Workspace`. It is a file-based advisory lock (`flock` on Unix, `LockFileEx` on Windows) under the sidecar's `locks/`, with a JSON holder record (pid, canonical root, start time) beside it. The record lets a contender tell a live holder, which it refuses, from a stale record a dead process left, which it steals, and lets `chan close` find the process serving a path; an admission lock serializes acquiring, publishing and stealing so two contenders cannot both create a writer. A second opener is refused at once with `WorkspaceLocked`; nothing blocks on a holder, and the desktop hands a `chan serve` to the running host instead of racing it. `probe_foreign_holder` is the read-side probe for status surfaces, answering present, absent or unknown, because a probe can fail to establish anything.

The lock is released last in teardown, after the index, the graph and the recovery worker are gone, so an open admitted for a root never meets the previous handle's index writer. Every lock the crate holds, tantivy's included, is released by an explicit unlock rather than by closing the file, because a descriptor inherited by a child process would otherwise keep the lock held until the child execs.

Reads take no cross-process lock: tantivy is multi-reader safe and sqlite in WAL mode serves readers beside the writer. Inside the process the graph writer sits behind a mutex, graph reads come from a pool, and one `write_serial` mutex is the boundary for every mutation of derived state; filesystem reads and bounded streams never take it.

## Opening a workspace

```mermaid
sequenceDiagram
  participant App as chan-server or CLI
  participant Lib as Library
  participant WS as Workspace
  participant Rec as recovery worker
  App->>Lib: open_workspace(root)
  Lib->>Lib: claim the registry row, take an fd permit
  Lib->>WS: open: writer lock, RootedFs, index and graph sidecars
  WS->>WS: sweep expired trash and stale draft staging
  WS-->>Lib: handle plus RecoveryPlan (markers, journal, readiness)
  Lib->>Rec: start the plan: replay, reconcile or full rebuild
  Lib-->>App: Arc of Workspace (readiness: Recovering or Ready)
  App->>WS: boot, from the CLI only: try to initialize the report when reports are on
  Rec-->>WS: finish_recovery: readiness becomes Ready
```

*An open returns a usable handle at once; derived state catches up on its own worker and `readiness()` says when it has.*

The index and graph sidecars open during construction so readiness can be classified without visiting the tree. The plan is metadata-only: a stale rebuild marker, or a populated graph beside an empty index, schedules a full rebuild; a pending journal schedules replay; a warm populated pair schedules reconcile; an empty cold pair skips the tree. A saved report schedules a reconcile at least, and that pass rescans the report (see The report). A workspace with no saved report keeps it cold until an aggregate reader asks. chan-server never calls `boot()`; only the CLI does, after `chan workspace reports enable` and after `chan workspace add` with `--reports` or `--semantic-search`, and when reports are on it tries to initialize the report there before the command returns, loading a saved report or scanning when there is none; a failure is logged as a warning and the command still succeeds.

## Root availability

A root is in one of three states, and the difference is load-bearing. Healthy is the ordinary case. Gone (`WorkspaceRootMissing`) is terminal: the directory was deleted or replaced by something that is not the same directory, and the user clears it by turning the workspace off and on. Unreachable (`RootUnavailable`) is a transport failure: a network filesystem whose client stalled, died or was remounted answers `ENOTCONN`, `ESTALE` or `EIO`, not `ENOENT`, which says nothing about whether the content still exists. Folding that into "gone" would tell an editor its file was deleted when the file is fine and the mount is not, so callers hold their state and retry.

`ensure_root_available` checks the live path, because the capability handle stays usable after its directory is removed and a host about to publish a tenant cannot infer availability from the handle alone. `revalidate_root` adopts a remount in place: a dead FUSE connection answers `ENOTCONN` forever on the retained descriptor even after a fresh mount appears at the path, and reopening is refused because this process still holds the writer lock. A remount is adopted only when the root resolves to the same path with the same inode on a new device; a different directory stays gone. chan-library's health probe drives it, so a workspace recovers without a restart.

## The watcher

`Workspace::watch` returns an owned `WatchHandle` over a supervised watcher. The consumer implements `WatchCallback`, a `Send + Sync` trait object called from the watcher's threads; events are owned, serializable values a consumer can forward across a socket unchanged. The handle reports health (starting, healthy, degraded, stopped), retries a partial registration with growing spacing, and reclaims its thread synchronously on stop or drop.

Registration follows the scope policy. On Linux and FreeBSD the supervisor walks the tree itself, never registers an excluded subtree, and picks up directories created later; on macOS and Windows each root takes one native recursive watch and dispatch mutes excluded paths. FreeBSD runs chan's own kqueue backend because kqueue holds a descriptor per watched path and notify's backend re-adds directories recursively past any policy; chan's holds descriptors against a process-wide budget and polls files that do not fit.

Dispatch applies the active policy with two deviations: `.chan` and VCS internals are never configurable, and `.git/HEAD`, `.git/index` and `.hg/dirstate` are forwarded although their directories are pruned, because the indexer keys checkout-storm detection off them. Every event carries the policy generation sampled at dispatch, so a consumer can discard work tagged with a replaced policy. A `ProviderError`, or an event whose path maps into no root, means the stream is no longer trustworthy and the consumer reconciles. When the report is active, events fan into its index before the user's callback runs.

Live graph and search indexing is chan-server's: its indexer is a hosted coordinator that subscribes through `Workspace::watch`, debounces per path, drives `index_file`, `forget_file`, `forget_subtree` and `reconcile`, and also claims the open-time recovery passes and runs the report jobs ([Documents, drawings and files](../chan-server/design.md#documents-drawings-and-files)). A rename event that names a single path, as FSEvents reports each end of a move, can name either end, so the consumer checks it with `parent_lists_name`, which on a case-insensitive volume also tells the old spelling of a case-only rename from the file.

The standalone Files window serves the whole machine from `/`, where a recursive watch is unacceptable; its per-directory watch lives in chan-server, scoped to live subscriptions, and is the one watcher outside this crate.

## The scope policy

`IndexScopePolicy` is one immutable value per policy generation, sampled by every walk the crate makes: bootstrap, filtered listings, the graph and index builds, reconcile, the report and watch registration. It encodes hard exclusions (`.chan`, VCS internals, the reserved atomic-write names), gitignore exclusions, and configured exclusions: the registry's `index_excluded_dirs` unioned with the workspace's own additions, matched by directory basename at any depth. Changing the setting swaps a new policy and requests a reconcile. The raw `list` and `list_tree` stay unfiltered, so a user can open a file inside `node_modules` on purpose.

## The search index

tantivy backs BM25 over per-heading chunks (`Headings` is the default chunking, one chunk per ATX section; `WholeDoc` and `Fixed` are the alternatives). Each chunk stores its path for delete-by-path and its body so snippets need no second read of the source. The index config persists the schema version, the embedding model id, the chunking strategy, the workspace's excluded directories and the model that produced the vectors on disk. Toggles that are not search cache (`semantic_enabled`, off by default; `reports_enabled`, on by default; the screensaver) live in `dashboard.toml`, so a reindex or a vector wipe cannot reset them.

With the `embeddings` feature (on by default) the index also keeps per-chunk dense vectors from candle running BGE-small, one shard per file. `SearchMode` is `Bm25`, `Semantic` or `Hybrid`; hybrid runs both and fuses with reciprocal-rank fusion. Hybrid is effective only when the workspace opts in and the configured model resolves from the per-machine cache; otherwise the query degrades to BM25 and the result says so, which a `--no-default-features` build always reports. Embedding runs on the CPU by default because the Metal backend exhausts GPU memory on large workspaces; `CHAN_ENABLE_GPU=1` opts into the accelerator at runtime.

The model downloader uses one blocking ureq agent configured through [chan-tls](../chan-tls/design.md), with a 10 s connect bound, a 60 s bound on each read and the user agent `chan/<version>`. A cached file is resolved before the agent is initialized. Each model in the model table (`config::EMBEDDING_MODELS`) pins a Hub commit and the sha256 and size of every file chan downloads; a request names that commit (`<model>/resolve/<commit>/<file>`), and the Hub is asked nothing else. A model whose table entry pins no copy of a file the embedder reads is refused before any request, in plain words; no model chan offers is one. `BAAI/bge-m3` left the table because its repository publishes no `model.safetensors`. A workspace whose index config names a model chan does not offer loads with the default model in its place, and Settings and `chan workspace index status` say why until a model is chosen. Settings offers to keep the default, which ends the note and keeps its vectors. The agent uses the `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` lookup, including lowercase variants and SOCKS; ureq does not consult `NO_PROXY`. It refuses an HTTPS-to-HTTP redirect. Same-host redirects retain the Hub bearer; a different host receives no bearer. If a request fails while none of the configured proxy values is usable, it reports the first unusable proxy setting instead of its transport error. Certificate refusals retain the transport detail and carry `EmbedError::Certificate`; other download failures carry `EmbedError::Download`. The CLI and HTTP error surfaces display both.

The per-machine cache holds each model as plain files at `models--<org>--<model>/snapshots/<commit>/<file>`, with `refs/main` naming the commit: hf-hub's directory scheme, without its `blobs/` and links. A download writes `<file>.part` beside the file, hashes the bytes as it writes them (the kept prefix first when it resumes), and renames the part into place only when its sha256 is the pinned one; `refs/main` is written after, best effort, as on a hit. A resumed download that hashes wrong empties the part and fetches the whole file once more in the same call, unless the resume was answered with the whole file; a download that hashes wrong from zero, a whole-file answer included, fails with the part emptied. A blocking lock per file serializes two downloads of it, bounded by the holder's own timeouts; the waiter rechecks the cache once it holds the lock and reuses the winner's file. Partial `.part` files resume at their byte count, with the response's range and length checked against the pinned size. An oversized part restarts from zero under the lock. If a server ignores the resume range and sends the whole file, as a 200 or as a 206 of every byte, the client validates its headers, truncates the part and consumes that body in the same call; a reply at any other range, or one longer than the size asked, empties the part, so the next attempt starts clean. A cache an earlier version wrote, in hf-hub's layout of blobs and links at whatever commit `main` then named, opens offline. All of a model's files come from one snapshot, resolved once per open after the files are fetched: the pinned one while it holds every pinned file, else the complete one `refs/main` names, else the pinned one a download is filling, so files of two snapshots are never mixed. The resolver and the seeder count a model downloaded by that same rule. A hit in the pinned snapshot names its commit in `refs/main` when the ref names another, and once a file is published at its pin, the part an earlier chan left for it in `blobs/` (named by its sha256) is removed. A model that fails to decode, load or probe is fetched once more only when a cached file misses its pin: the model's cache is removed and the files are downloaded again. A failure with every file as pinned (an accelerator error, say) surfaces with the cache kept, as do download, certificate, proxy and filesystem errors. An interrupted body retains the bytes received so far for another attempt. The cache stores only chan-managed model data, outside the workspace's user-content facade.

A full build fans reads and chunking across a bounded worker pool and funnels chunks to the single main-thread writer:

```mermaid
flowchart TB
  Files["list_indexable -> files[]"]
  Budget["aggression.budget(): worker_count, queue_bound, embed_batch_chunks"]
  Fd["fd_budget: cap_index_read_workers + pace_reindex_worker"]
  Ch["bounded sync_channel(queue_bound)"]
  subgraph Pool["bounded read + chunk worker pool"]
    W1["worker: read_to_string + chunking::chunk"]
    W2["worker: read_to_string + chunking::chunk"]
  end
  Drain["main thread: drain rx (only writer)"]
  Forget["read failed: delete the vector shard, then queue the BM25 delete; record the skip"]
  Bm25["bm25.index_chunks(rel, chunks)"]
  Skip{"on-disk shard (model, body_hash) matches?"}
  Pend["accumulate pending chunks"]
  Flush{"pending_chunks >= embed_batch_chunks?"}
  Commit["bm25.commit() then flush_embed_batch (embed forward pass)"]
  Shards["per-file vector shards"]
  Final["tail flush, orphan cleanup, final bm25.commit, stamp vectors_model -> BuildSummary"]

  Budget --> Fd
  Fd -->|"caps worker_count"| Pool
  Files -->|"file indices via AtomicUsize next"| Pool
  W1 --> Ch
  W2 --> Ch
  Ch -->|"WorkerOut"| Drain
  Drain -->|"read error"| Forget
  Forget --> Drain
  Drain --> Bm25
  Bm25 -->|"if do_vectors"| Skip
  Skip -->|"match: embeds_reused++"| Drain
  Skip -->|"no match"| Pend
  Pend --> Flush
  Flush -->|"below threshold"| Drain
  Flush -->|"threshold reached"| Commit
  Commit --> Shards
  Drain -->|"channel drained"| Final
  Final -.->|"tail flush"| Shards
```

*`build_all` reads in parallel but writes from one thread, commits BM25 per embed flush, and skips the embed pass for files whose shard already matches.*

`SearchAggression` (conservative, balanced, aggressive) sizes the worker count, the queue and the embed batch, and cores are held back so the server's runtime and the UI thread keep breathing during a reindex. One writer thread keeps tantivy contention and embed ordering simple, and each flush commits BM25 before the forward pass so the vector count, the progress events and the BM25-to-hybrid upgrade advance in visible steps during a long cold build. Embedding dominates the cost of a rebuild, so it is checkpointed per file: a shard carries a hash of its chunk bodies, and a rebuild skips the embed pass when the shard's model and hash match a fresh re-chunk, since identical chunks under one model produce identical vectors.

`Workspace::workspace_search` is the unified retrieval contract the transports share: one owned request combining optional content retrieval, lexical matching of files, directories, tags, mentions, contacts and languages, exact typed selectors, and bounded breadth-first traversal of the graph, with normalization and hard caps applied once here. It never initializes a cold report or triggers a rebuild, and during recovery it returns an explicit not-ready envelope rather than partial rows.

Dashboard coverage uses the committed BM25 reader. Its generation identifies the searchable snapshot and `indexed_path_set` reads its paths with cancellation checks. The caller can compare those paths with the live scoped tree and retain only directory counts. File activity is independent of when a commit makes a file searchable.

## The graph

sqlite (rusqlite, bundled) backs the graph. `nodes` are Markdown documents and contacts keyed by path, with title, basename, stat stamp, and a contact's emails and aliases; `edges` are `(src, dst, kind, anchor)` with kind `Link`, `Mention` or `Tag`, the anchor in the primary key so one file can link the same target through two anchors; `headings` are the in-file anchors; `text_files` stamps non-Markdown text for reconciliation without making it a node. A tag is an edge destination, never a node. Directories and the report's languages are not stored: the workspace search joins them in memory from the tree walk and the report.

One writer connection sits behind a mutex and reads come from a pool of WAL readers, so the per-keystroke `[[` typeahead never waits on a reindex write. A full rebuild stages each file into `staging_*` tables, each file its own committed transaction, and swaps staging into the live tables in one transaction; readers see the old graph until that commit, and a crash mid-rebuild resumes from the staging cursor. The rebuild lists only the in-scope files the index reads, and the listing's cap (`LIST_TREE_LIMIT`, 500,000) counts those, so directories and files the index never reads do not fail it.

`replace_file` writes a file's node, outgoing edges and headings; `forget_file` removes them. Neither touches the edges other files own into a removed path: those describe the linking file's body, which still carries the link, so backlinks keep naming the notes that point at a removed or renamed path and the links are in place when the path returns.

### Link resolution

Two path forms coexist on purpose. The API speaks workspace-rooted paths; a Markdown body keeps hrefs in the form the renderer expects, which for GitHub-style Markdown is relative to the file containing the link, so the note keeps rendering outside chan. `markdown::normalize_href(href, source_dir)` is the bridge, applied before an edge is written:

1. A fragment-only `#anchor` is intra-document and yields no edge.
2. A URL scheme (a `:` ahead of any `/`, `#` or `?`) is external and yields no edge.
3. A trailing `?query` and `#anchor` are stripped; the anchor is kept on the edge's own column.
4. An href starting with `/` is workspace-rooted; otherwise it is joined to the source file's directory.
5. `.` and `..` collapse lexically; a `..` past the root yields no edge.

Wiki links keep the picker's convention: `[[Contacts/Jane]]` and `[[/Contacts/Jane]]` are workspace-rooted, and a target starting with `./` or `..` opts into source-relative resolution. The same normalizer is hand-ported to TypeScript for the editor's click handler, so on-disk edges and in-editor navigation agree on every target.

### Link autocomplete and contacts

`link_targets` backs the `[[` typeahead from the graph alone: an empty query returns the most recently edited files, and a non-empty query ranks in four tiers (basename prefix, basename substring, title substring, heading substring), with heading hits capped at half the limit so one heading-heavy file cannot drown the file matches.

A contact is any Markdown file whose frontmatter carries `chan: { kind: contact }`, wherever it sits; `Contacts/` is only the importer's default destination. The graph stamps such a node `Contact` and keeps its emails and aliases as columns, so the `@` picker and the `@@alias` mention resolver query sqlite instead of re-parsing frontmatter. The importer (Google Contacts CSV) writes one note per contact through the ordinary write path, with the contact data in the body so an editor that shows frontmatter still shows a note; imported notes are user-owned the moment they land, and re-import skips or overwrites, never merges. A note absent at the importer's look is created exclusively whatever the overwrite choice, so a file another program puts at its name first is kept and the contact is skipped.

## Recovery of derived state

The graph and the index are two stores with no shared transaction, so the crate keeps them convergent with a journal, a marker and a diff pass, all under `write_serial`:

- `pending_writes.json` records each per-file operation before either store is touched and clears it after both commit; a crash between the two leaves the entry, and `replay_pending_writes` re-runs it against current disk truth on the next open.
- `rebuild.inprogress` is written before a full rebuild and removed after the index commits; its presence at open means the two stores may disagree, so the open seeds a full rebuild while `needs_rebuild` keeps readiness truthful. A rebuild whose listing is over its cap refuses before it touches either store, so it removes the marker it wrote and keeps one an earlier pass left. A claimant finishes such a pass with `RecoveryOutcome::Failed`, which completes its generation without a retry.
- `reconcile` walks the live tree, compares each indexable file's `(mtime, size)` against its graph stamp, indexes only the deltas and forgets rows whose paths are confirmed gone or excluded. It is the convergence path for a cold open after offline edits, for watcher overflow, and after a replay. `index_file` stats before it reads, so a concurrent writer leaves the stamp older than the content and the next reconcile catches it; the opposite order would stamp new metadata onto old content and the drift would persist until a full reindex.

A small coordinator tracks this work as generations. `request_recovery` coalesces repeated signals into one pending pass and upgrades the action by dominance (`FullRebuild` over `Reconcile` over `Replay`); a signal during an active pass creates exactly one newer pending generation, so completing stale work cannot clear it. `begin_recovery` and `finish_recovery` bracket a pass, and `readiness()` projects the snapshot as `Ready` or `Recovering` for every consumer. A host may install a `RecoveryDriver` to claim passes itself, as chan-server does; otherwise the workspace's startup worker runs the open plan.

```mermaid
stateDiagram-v2
    [*] --> Open
    state "Ready: completed >= current" as Ready
    state "Pending generation N" as Pending
    state "Active generation N" as Active
    state "Pending generation N+1" as Newer

    Open --> Pending : marker, journal, or warm sidecars
    Open --> Ready : empty cold sidecars
    Ready --> Pending : provider or policy signal
    Pending --> Active : begin_recovery
    Active --> Newer : signal during active pass
    Active --> Ready : complete, no newer pending
    Active --> Pending : retry same generation
    Newer --> Pending : complete stale active pass

    note right of Active
      coordinator mutex released during work
      stale tags cannot clear newer pending work
    end note
```

*Durable markers seed recovery, monotonic generations keep a stale completion from hiding newer work, and coalescing bounds repeated provider loss to one follow-up pass.*

Progress is the push side of the same story: long operations (reindex, rename with link rewrite, contact import, reset, model load) report through one `ProgressCallback` with a stage, counts, an optional label and an advisory ETA. Events are best-effort hints fired on the producer's thread; the on-disk state and `recovery_status()` are the authority.

## Drafts

Scratch work (the editor's new untitled document) lives outside the user root under the sidecar's `Drafts/<name>/`, one directory per draft so pasted images stay beside the primary file, with discards in a flat `drafts-trash/` and drafts in flight under `drafts-staging/`. Nothing enters the user's directory until promotion, so drafts do not travel through git or a sync client. An older `.Drafts/` inside a user root is ordinary content.

The `drafts` module is a path-parameterized primitive layer with no root of its own. `DraftStore` supplies the root: the embedder's state directory for the standalone Files window (only the embedder knows whether that is the desktop's chan home or a devserver's state directory), the metadata-key sidecar for a workspace. The store owns lifecycle only; promotion targets are resolved by `Workspace` or `MiniWorkspace`, never by the store, so the path guards stay in the facades instead of growing a third copy. A workspace draft's content is served through a draft-only capability root with a per-draft lifetime marker, so a reset or discard retires the identity and a stale writer cannot reach the directory through a cached handle. A draft, in either store, is built in its store's `drafts-staging/` and published into `Drafts/` by `no_replace::publish`, so a name another writer took first, even by an empty directory, is kept, and readers that list `Drafts/` without a lock see a draft complete or not at all, except where a filesystem without the native call has it installed child by child. Each store sweeps the staging entries it made more than an hour ago when it opens: a workspace store under the writer lock, the standalone store with that age as its only guard.

A promotion never replaces what is at its target. It copies the draft into the target's folder under a name claimed by an exclusive create (a `.chan-write-` temporary for a single file, a stage directory made by an exclusive `mkdir` for a draft with attachments) and publishes it with `no_replace::publish_tracked`: a target that is there, or is taken after the promotion's look, is kept, the promotion is `PathAlreadyExists` naming it, and the draft stays. A draft merged into an existing directory publishes its top-level entries in name order, each only where nothing has its name, and when one is refused takes the earlier ones back by what each placed (`Placed`, under Writes), never as a subtree, so a file another writer put inside a directory the merge placed stays. Before the draft is retired, every directory that received a name is synced; a sync that fails takes the whole publication back the same way and keeps the draft, so a draft is removed only once the copy that replaces it would survive a crash. A workspace draft is then retired into `drafts-staging/` by one rename and removed there; a standalone draft is removed in place.

## The trash

`remove` is reversible until the user purges or the retention window elapses. An entry is a directory under the sidecar's `trash/` holding the moved payload and a metadata file written last, so a half-written entry has no metadata and the next sweep reclaims it as junk. On the same filesystem the move is one rename; across filesystems it is copy then remove, with the metadata written between the two so a failure leaves a complete entry plus a partial source rather than data loss. Restore refuses to clobber a live entry it finds with `TrashOccupied`; that look and the plain rename that follows are separate calls, so an entry another writer puts at the path between them can be replaced.

Retention is 30 days and collection is lazy: workspace open and every trash call sweep expired entries, with no background thread, matching the crate's synchronous rule. A trash root holds entry directories only, since anything else inside a swept root would be reclaimed as junk. The one entry the sweep must keep is marked: when a move already took the content out of the workspace and neither the metadata write nor moving it back succeeded, the payload is the only copy, and a `recover-me.txt` beside it names the original path for manual recovery.

## The report

The workspace owns one incremental `chan-report` index. A single-file request counts the opened file under the current scope policy. It can answer while the shared report is cold. An aggregate reader claims initialization or waits for its owner. The owner loads the JSONL when compatible or scans the workspace, reporting how many files it has examined. A cancelled or failed owner releases the claim. Other readers can take it up.

During the first build the watcher records changed paths, including both ends of a rename. The builder reads their current contents again before publishing. A directory change, watcher loss, policy change or overflow of the bounded path set restarts the scan. Publication and watcher handoff use the same lock. Subsequent changes update the index incrementally. A replacement scan keeps the previous index until the swap. The graph can take a ready snapshot only for the current policy generation.

The writer debounces flushes and replaces the JSONL atomically. Disabling reports stops initialization, retires the writer and removes the file. Enabling leaves the report cold, and reading the setting starts nothing. A persisted report owes a rescan on the next recovery pass after an open or a watcher loss, because the incremental index cannot tell which rows the lost events touched.

## Smaller components

- Bootstrap snapshot: `bootstrap()` is a stat-only, scope-filtered walk returning the tree shape, counts and sizes, so the file browser and graph render before any index exists; deeper levels load lazily per directory.
- Session blobs: `put_session` and friends store opaque host JSON under `sessions/` by flat key with atomic writes; the schema is the host's.
- Metadata archive: export and import of the `index`, `graph`, `report` and `sessions` subtrees as a zstd tar with a versioned manifest, so caches move between machines without re-deriving; drafts, recovery records, locks, tokens and trash are excluded. The graph is snapshotted through `VACUUM INTO` and the index from one published commit, with the journal and rebuild marker captured between the two, so an imported workspace whose index lags its graph replays or rebuilds on open. Entry paths and sizes are bounded on import.
- Teams config: a schema-only module so the server and the CLI serialize team files identically; no team behaviour lives here.
- VCS detection: a pure stat walk that tells `chan serve` when a path sits inside a git, Mercurial or Subversion checkout and would be better served at the repository root. It never runs a VCS binary and stops at a mount boundary, at `$HOME` and at the filesystem root.

## Schema versioning

- Graph: `PRAGMA user_version`, with idempotent migrations applied on every open; each wraps its schema change and the version bump in one transaction so a crash mid-migration re-runs cleanly, and an older binary skips unknown higher versions.
- Search: the index config's schema version is persisted with the model id and chunking strategy; a mismatch wipes the index and rebuilds on the next open. A configured model that differs from the model stamped on the vectors wipes only the vectors, since BM25 is model-independent.
- Vector shards: each shard carries its own format version; a mismatch skips that shard alone, leaving BM25 and the healthy shards available, so a shard-format bump never invalidates the whole index.
- Report: `chan-report`'s schema version is checked on load; a mismatch discards the cache and rescans.

A bump in any store destroys only chan-managed cache. The user's files are never touched.

## Error model

The three facades return one umbrella `ChanError`, so a caller matches a single enum, and its payloads are strings, paths and integers: a dependency error converted into it keeps only its display text, which keeps the public type free of dependency types. Lower-level modules (`index`, `metadata_archive`) keep their own error types, and `IndexError` converts into `ChanError`. Foreign I/O errors preserve the not-found kind as `NotFound`, so the server maps it to a 404 without parsing platform text.

The variants group as sandbox and gate refusals (`PathEscape`, `SymlinkEscape`, `SpecialFile`, `NotEditableText`); registry and lock state (`WorkspaceLocked`, `WorkspaceAlreadyOpen`, `WorkspaceFdPressure`); root availability (`WorkspaceRootMissing`, `RootUnavailable`); write outcomes (`WriteConflict`, `PathAlreadyExists`, `WriteTooLarge`, and `NoReplaceUnsupported` for a move the filesystem cannot do without the risk of replacing or losing a file); budgets (`ListingTooLarge`, `ArchiveLimit`); trash and draft state; streamed request bodies that ended or stalled before a write was made (`IncompleteBody`, `BodyStalled`), which are the client's failure rather than the workspace's; subsystem errors carrying display text (`Search`, `Graph`, `Watch`, `Report`, `Io`); and `Cancelled`.

## API shape

The interface is synchronous: no public `async fn` and no runtime dependency, so a caller without a runtime calls it directly and an async caller offloads to a blocking thread. `Library` is a cheap clone, `Workspace` is shared as `Arc<Workspace>`, and watch and progress events arrive through callback traits as owned, serializable values rather than streams or channels, so a consumer can forward them across a WebSocket without an intermediate type. The CLI, the server and the desktop link the same crate and share its atomic-write, sandbox and blob semantics instead of reimplementing them.
