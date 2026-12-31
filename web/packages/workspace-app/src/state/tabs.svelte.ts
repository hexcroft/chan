// Tab + pane state.
//
// The layout is a binary split tree of panes. Each pane holds an ordered list
// of tabs and an active tab id. Splits can be horizontal or vertical and
// nested arbitrarily.

import { flushSync, untrack } from "svelte";
import { SvelteMap, SvelteSet } from "svelte/reactivity";
import { privacy } from "@chan/web-shared/privacy";
import { programSummary, programVisual, type ProgramStatus } from "./programStatus";
import type { TmuxConsent } from "./tmuxConsent";
import type { TmuxPaneRef } from "./tmux";
import type { TerminalProgram } from "./terminalProgram";
import {
  admittedWrite,
  api,
  sessionWindowId,
  usesStandaloneFiles,
  WriteNotAdmittedError,
  type ChosenOver,
  type ConflictDisk,
} from "../api/client";
import { ApiError, apiErrorCode, errorText, UncertainOutcomeError } from "../api/errors";
import type { SourceEvidence } from "../api/moveEvidence";
import {
  clientPathOf,
  displayPath,
  isDraftClientPath,
  persistedPath,
  revivedPath,
} from "../api/fileIdentity";
import type {
  DraftPromoteResponse,
  FileResponse,
  FileWriteResponse,
  TerminalRosterEntry,
} from "../api/types";
import type { FindRange } from "../editor/find";
import {
  renderedCaretForSourceCaret,
  sourceCaretForRenderedCaret,
} from "../editor/caret_mapping";
import { stripTrailingWhitespaceText, trailingWhitespaceChange } from "../editor/tools";
import { parseSlidesSpec } from "../editor/slides";
import { forgetLinkKinds } from "../editor/widgets/wikilink";
import { dirsAbove } from "../graph/indexingSpine";
import { openedForPath, selectionOfScope } from "../graph/selectionView";
import { confirmState, uiConfirm } from "./confirm.svelte";
import { windowCaps } from "./windowCaps";
import { filesContext } from "./fileContext.svelte";
import { editorToolsPrefs } from "./editorTools.svelte";
import { classifyPath, isCsv, isEditableText, isExcalidraw, isJson } from "./fileTypes";
import { basename } from "./format";
import type { FileKind } from "./kinds";
import {
  createTerminalKeyboardProtocolState,
  resetTerminalKeyboardProtocolState,
  restoreKeyboardProtocolState,
  serializeKeyboardProtocolState,
  type SerializedKeyboardProtocolState,
  type TerminalKeyboardProtocolState,
} from "../terminal/keymap";
import { isMobileTouchHost } from "../terminal/mobileKeyboard";
import type { SubmitAgent } from "../terminal/submitMode";
import {
  DEFAULT_VNC_PORT,
  validateVncTarget,
  vncTabShortLabel,
  vncTargetUri,
  type VncTarget,
} from "../vnc/target";
import { notify, statusShows } from "./notify.svelte";
import {
  isRichPromptToolbarOpen,
  isRichPromptVisible,
  setRichPromptToolbarOpen,
  showRichPromptForTab,
} from "./richPrompt.svelte";
import {
  defaultTeamConfig,
  type TeamDialogConfig,
  type TeamDialogRequest,
} from "./teamDialog.svelte";
// `isDraftPath` comes from the side-effect-free `workspace.svelte`
// leaf module (NOT store.svelte), so importing it here doesn't trigger
// store's eager draft-promotion-sink registration. See the cycle note
// below.
import { isDraftPath } from "./workspace.svelte";
import { decidingStale, DraftGoneError, draftGone, noteDraftBorn, onDraftsListed, refreshDrafts } from "./drafts.svelte";
import { reportUncertainOutcome } from "./mutationReport";
import {
  boundPumps,
  configureTabDocs,
  hubFor,
  installColdTabDoc,
  installTabDoc,
  liveSyncOptedOut,
  loadMayBePumped,
  loadsPumped,
  pumpBindingOf,
  pumpFor,
  reapTabDocs,
  hubHoldsText,
  replicaBase,
  replicaOf,
  replicaReadingOf,
  replicaRisks,
  replicaSynced,
  resumeTabDoc,
  retireTabDoc,
  startReplicaSync,
  unconfirmedInherited,
  unconfirmedUnderAllocator,
  type PumpBinding,
  type ReplicaRisk,
} from "./tabDocs.svelte";
import { beginLoadSlot, claimColdCopy, endLoadSlot, sweepAtInstall, type ColdClaim, type InstallSweep, type LoadSlot } from "./recoveryOffers.svelte";
import type { Mirror } from "./replica/mirror";
import {
  lineageOf,
  markRetirementSpent,
  markSpent,
  MAX_SEQ,
  queueOf,
  resolveQuestion,
  restoreFromRecovery,
  unprovedRetirements,
  type Question,
  type Replica,
} from "./replica/replica";
import {
  clearCaretsUnder,
  readCaret,
  recordCaret,
  rekeyCaret,
} from "./caretIndex";
import { newUuid } from "./ids";
import { closeBarrierOp, closeBarrierRefuses } from "./closeBarrier.svelte";
import {
  bumpLocalEdit,
  COPY_FAILURE_SENTENCES,
  copyFieldsOf,
  copyStatus,
  endTabLifetime,
  flushEditsBeforeLeave as leaveWithEditsKept,
  flushEditsToRecovery as storeEditsForRecovery,
  freshAllocator,
  inputUncaptured,
  isWriteFenced,
  keepTextAsCopy,
  leaseAllocator,
  localEditRevision,
  noteInputHold,
  numberingAllowed,
  onLifetimeChange,
  proveSpentHeld,
  registerRecoveryHost,
  removeKey as removeCopyKey,
  retainCopy,
  storeAlternative,
  storeCopyNow,
  type CopyFailure,
  type RetainedCopy,
} from "./recoveryCopies.svelte";
// The close controller and the close reading read the live sessions, which
// import this module and register with it at their load, so neither can be
// imported here statically: a tab's or a pane's close loads them when it
// starts (`takeClose`). Their types cost nothing at run time.
import type { LocalClose } from "./closePreflight.svelte";
import type { CloseReading } from "./closeState.svelte";
// `uiPathPrompt` lives in store.svelte, which has a TOP-LEVEL side
// effect (`registerDraftPromotionSink(...)`) that calls back into THIS
// module. A static `import { uiPathPrompt } from "./store.svelte"`
// here would force store's module body to run during tabs' own
// module-eval (whenever a file imports tabs first), and store's eager
// sink registration would touch `draftPromotionSinks` before it is
// initialised -> a fatal init-order crash in every tabs-first test.
// So we import it LAZILY inside `saveDraftTabToWorkspace` (a dynamic
// import resolved at user-action time, long after both modules have
// finished initialising). This is the correct way to consume a
// cyclic dependency whose other side has an eager side effect.

let nextId = 1;
function id(prefix: string): string {
  return `${prefix}-${nextId++}`;
}

/// Render mode for a file tab.
///   - `wysiwyg`: markdown-class only. Live rendering of markdown
///     via the custom CodeMirror Wysiwyg extension.
///   - `source`: raw source text in a CodeMirror editor. Available
///     on every tab as the lowest-common-denominator surface.
///   - `pretty`: collapsible-tree renderer. JSON only today.
///   - `table`: tabular renderer with click-to-edit cells. CSV /
///     TSV only today.
///   - `canvas`: interactive Excalidraw whiteboard. `.excalidraw`
///     only; source mode exposes the raw scene JSON.
export type Mode = "wysiwyg" | "source" | "pretty" | "table" | "canvas";
export type EditorSelection = { from: number; to: number };
export type OpenFileOptions = {
  focus?: boolean;
  initialSelection?: EditorSelection;
  side?: PaneSide;
  /// Force the caret to document top, overriding any persisted/restored
  /// position. Set by explicit user-driven opens (File-Tree click, File
  /// Browser open, create, duplicate, `cs open`); omitted by implicit opens
  /// (search, wiki/mention links, backlink navigation) so they keep their
  /// jump target or last-known caret.
  landAtTop?: boolean;
  /// The view a tab moved from another window had there: its mode, taken
  /// when it is valid for the path, and whether its Details and its Outline
  /// were open. A new tab takes them; a tab already open for the path keeps
  /// its own.
  mode?: Mode;
  inspectorOpen?: boolean;
  outlineOpen?: boolean;
  /// The close op this open is a step of, which the close barrier lets
  /// through (`closeBarrierRefuses`).
  byOp?: string;
};

/// Default mode for a freshly opened file. Excalidraw scenes land in
/// "canvas" (the interactive board); JSON tabs land in "pretty";
/// CSV/TSV tabs land in "table"; markdown-class tabs stay on
/// "wysiwyg"; everything else (other text formats) opens in source
/// mode because that's the only mode they have.
function defaultModeForPath(path: string, fileKind: FileKind): Mode {
  if (isExcalidraw(path)) return "canvas";
  if (isJson(path)) return "pretty";
  if (isCsv(path)) return "table";
  return fileKind === "text" ? "source" : "wysiwyg";
}

/// Whether `mode` is a valid pair for the given path + file kind.
/// Workspaces the session-restore guard: a stale URL hash that pairs an
/// incompatible (path, mode) falls back to the default for that path.
function isModeValidForPath(
  mode: Mode,
  path: string,
  fileKind: FileKind,
): boolean {
  if (mode === "pretty") return isJson(path);
  if (mode === "table") return isCsv(path);
  if (mode === "canvas") return isExcalidraw(path);
  if (mode === "wysiwyg") return fileKind !== "text";
  // source is valid on every tab.
  return mode === "source";
}

function validateRestoredMode(
  persisted: Mode | undefined,
  path: string,
  fileKind: FileKind,
): Mode {
  if (persisted && isModeValidForPath(persisted, path, fileKind)) {
    return persisted;
  }
  return defaultModeForPath(path, fileKind);
}

/// Outline lists headings for document tabs in either editor mode.
export function tabHasOutline(tab: Pick<FileTab, "path" | "fileKind">): boolean {
  return (tab.fileKind === "document" || tab.fileKind === "contact") &&
    classifyPath(tab.path) === "document";
}

/// The style toolbar belongs to a rendered editor and its source counterpart.
export function tabHasStyleToolbar(
  tab: Pick<FileTab, "path" | "fileKind" | "mode">,
): boolean {
  if (isExcalidraw(tab.path)) return false;
  return tab.mode === "wysiwyg" ||
    (tab.mode === "source" &&
      (tab.fileKind !== "text" || isJson(tab.path) || isCsv(tab.path)));
}

/// Whether the tab shows its style toolbar: the user's choice when they
/// made one, else this device's default, which is on for a phone or tablet,
/// where the toolbar stands in for the keyboard's own bar, and off elsewhere.
export function styleToolbarShown(
  tab: Pick<FileTab, "path" | "fileKind" | "mode" | "styleToolbarOpen">,
): boolean {
  return tabHasStyleToolbar(tab) && (tab.styleToolbarOpen ?? isMobileTouchHost());
}

/// Per-tab find-on-page state. Lives only while the bar is open
/// (cleared on close); intentionally not serialized through
/// SerTab so a session restore doesn't re-open the bar with a
/// stale query.
export type FindState = {
  open: boolean;
  query: string;
  caseSensitive: boolean;
  matches: FindRange[];
  /// -1 when there are no matches; otherwise an index into
  /// `matches`. The active match gets the .find-match--current
  /// decoration; prev/next rotate this index modulo `matches.length`.
  currentIndex: number;
  /// True iff `matches.length` hit MAX_FIND_MATCHES on the last
  /// scan. The counter reads "10000+" instead of "N of M" when
  /// this is set so users know they're seeing a truncated count.
  truncated: boolean;
  /// Bumped every time app.find.open targets this tab. Lets an
  /// already-mounted FindBar re-focus its input instead of treating
  /// the command as a no-op.
  focusNonce: number;
};

export function makeFindState(): FindState {
  return {
    open: false,
    query: "",
    caseSensitive: false,
    matches: [],
    currentIndex: -1,
    truncated: false,
    focusNonce: 0,
  };
}

export type SlidePreviewMode = "preview" | "play";
export type SlidePreviewTabState = {
  open: boolean;
  index: number;
  mode: SlidePreviewMode;
};

/// Connection state of a drawing's live session (state/sceneSync.svelte.ts), mirrored on its tab:
///   - `connecting`: the session has not attached yet. The classic autosave is quiet in this state as in the next two (`isDocAttached`).
///   - `attached`: the server authority owns the drawing; saves flush through the session and the classic PUT path is suppressed.
///   - `reconnecting`: transient socket loss inside the grace window; autosave stays suppressed so a blip cannot race the authority's flush with a CAS PUT.
///   - `degraded`: the session has no working channel past the reconnect grace or the post-hello snapshot bound, the server answered a permanent error, or a save's flush failed. The tab is left to the classic autosave+CAS in it but for two waits: a push whose outcome is unknown, and a socket that is down and still being redialed (`isDocSavePaused`).
///   - `off`: the session has stopped for good and the classic paths run. The page's first dial closed with no frame, which reads as a server without the route and turns drawing sync off for the page, or the server closed the session; any close counts, the session's own attach timeout included. A tab with sync disabled, or one that is ineligible, has no session and so no state.
///
/// One save is refused in `degraded` and in `off` alike, where the classic path would otherwise run: a drawing's whose session has no board bound. Its buffer is the text of its load, and writing it would delete what the authority holds beyond it (`refusesFallback` in sceneSync).
export type DocSyncStatus =
  | "connecting"
  | "attached"
  | "reconnecting"
  | "degraded"
  | "off";

/// Complete save sentences are shared by their producers and every wrapper.
export const DOC_SAVE_SENTENCES = {
  stopped: "Save unconfirmed: live editing stopped before the server confirmed the last sent edits. Your text is still in this tab.",
  stoppedUnwritten: "Save unconfirmed: live editing stopped before the server confirmed it wrote the document to disk. Your text is still in this tab.",
  stoppedUnpushed: "Save unconfirmed: live editing stopped before the server confirmed the last edits. Your text is still in this tab.",
  waitingForDisk: "Save unconfirmed: waiting for the server to write the document to disk.",
  diskConflict: "Not saved to disk: the live document conflicts with the disk file.",
  classicRefusal: "Not saved: the file changed before this save.",
} as const;
const completeSaveSentences = new Set<string>(Object.values(DOC_SAVE_SENTENCES));

export function formatSaveErrorLine(reason: string): string {
  if (completeSaveSentences.has(reason)) return reason;
  const prefix = reason.startsWith("the server could not write it (") ? "Not saved to disk" : "Not saved";
  return `${prefix}: ${reason}`;
}

/// Whether a live session sends nothing of `t`'s text: the tab is in read
/// mode, or its file refuses writes.
export function tabSendsNothing(t: FileTab): boolean {
  return t.readMode || !t.fsWritable;
}

export const DOC_DISK_CONFLICT_BODY = "Use disk text replaces the shared live document, including other people's live edits, with the file on disk. Overwrite disk writes the server's live document over the external disk changes. Text in this tab that has not reached the server is not included in that write.";


/// A drawing's live session mirrored onto its FileTab (`FileTab.doc`).
export type DocTabState = {
  state: DocSyncStatus;
  /// Number of distinct OTHER WINDOWS with a live cursor on the same
  /// path. Self-window attaches are excluded and a peer's split panes
  /// collapse to one: the badge counts people, not editor mounts.
  /// > 0 means a peer badge is warranted.
  peers: number;
};

/// File-content tab: holds the editable buffer for any text-class
/// file (markdown documents, contact notes, and arbitrary source /
/// config text like .py, .json, .yaml).
export type FileTab = {
  kind: "file";
  /// File-kind discriminator inside the tab. Mirrors the wire kind
  /// in `TreeEntry.kind` and the unified taxonomy in `./kinds.ts`:
  ///   - `document`: markdown-class, wysiwyg + source available.
  ///   - `contact`: same as document with contact frontmatter; the
  ///     tab UX is identical, but downstream surfaces (inspector,
  ///     graph) treat it as a contact.
  ///   - `text`: any other editable text file. Source-mode only;
  ///     the wysiwyg toggle is hidden in the tab menu.
  /// Initialized from `classifyPath` on open (path-based; we don't
  /// have the wire kind in tabs.svelte without a circular import
  /// on store). Contact files therefore start out tagged as
  /// `document` and stay that way for the tab's lifetime; the
  /// inspector and tree continue to read the live wire kind so the
  /// "contact" identity surfaces everywhere it matters.
  fileKind: FileKind;
  id: string;
  /// One id per open life of the tab: an open, a restore from a saved layout
  /// and a reopen of a closed tab each mint a new one, even where a reopen
  /// takes the closed tab's `id` back, while a reorder, a move to another
  /// pane or side, a detach and an editor remount keep it. It keys the tab's
  /// recovery copy and its close bookkeeping, which belong to one life and
  /// must not pass to the next. Not persisted: a reload is a new life.
  tabLifetimeId: string;
  path: string;
  /// In-memory buffer; flushed on save.
  content: string;
  /// Last persisted content (for dirty detection).
  saved: string;
  /// Mtime returned by the last successful read or save. The
  /// nanosecond form is the CAS token on subsequent saves so an
  /// external edit between reads is detected as a 409 conflict
  /// rather than silently overwriting the disk-side change.
  /// Null when the file didn't exist yet (saved-from-empty); the
  /// server treats Some(None) as "expecting a fresh file".
  savedMtime: number | null;
  savedMtimeNs?: string | null;
  /// Version of the live doc/scene authority observed with the saved
  /// bytes. Required alongside the disk token for fallback PUTs while
  /// an attached authority still exists.
  authorityVersion?: number | null;
  /// The id of the server's document session object `authorityVersion`
  /// counts in, when that object named itself. The two are one statement:
  /// every writer of the version writes this with it, and a write echoes
  /// both, so the server never reads the number against another object.
  /// Null with a drawing's version, with a server that names no object,
  /// and wherever the version is null. Not persisted: a reload reads both
  /// again.
  authorityEpoch?: string | null;
  /// The live authority has retained divergent disk state and requires
  /// explicit conflict resolution.
  diskConflicted?: boolean;
  /// The disk's file time that conflict holds, as the last read or answer
  /// that said `diskConflicted` named it: null over a file that is gone,
  /// absent where none named it. What Overwrite disk decides over where the
  /// tab's session names none (`conflictDiskOf`). Not persisted.
  diskConflictMtimeNs?: string | null;
  /// That disk side's name, which the same read or answer named with its
  /// time (`takeConflictDisk`): absent where none named it. Not persisted.
  diskConflictSide?: string;
  mode: Mode;
  loading: boolean;
  loadProgress?: { loadedBytes: number; totalBytes: number | null };
  /// A failed load leaves no complete buffer to edit, so the file tab shows
  /// this in place of its editor.
  error: string | null;
  /// Why a save wrote nothing while its buffer stays in the editor. A
  /// drawing parse error follows the buffer; a failed classic request stays
  /// until a later request settles; an unresolved live push remains until an
  /// authority answer or fresh reconciliation permits a writer to save.
  /// Kept apart from `error`, which replaces the editor.
  saveError?: string | null;
  /// A live push whose outcome is unknown must not race a classic PUT.
  /// Kept on the tab across a session release until an ack or a fresh
  /// authority reconciliation establishes the outcome.
  unresolvedLivePush?: boolean;
  /// A save was withheld for that push. Keep the dirty dot and close
  /// warning until a confirmed live flush or a classic PUT writes it.
  unresolvedLiveSave?: boolean;
  /// A text the save refused has not been written since. While set, the tab
  /// takes no live session, so its saves stay with the classic path and the
  /// tokens of its load, and the write of the text meets the conflict check
  /// rather than a session's newer base. Cleared by a write that lands, a
  /// load, or the buffer returning to the file's text; not by the check
  /// passing or by a rename, since neither writes the text.
  refusedUnwritten?: boolean;
  /// The tab's writes create only (`if_absent`): Save here on a missing file
  /// writes the tab's text back to its path and never over a file another
  /// program put there, which the server then refuses as the write conflict
  /// and the person meets as one. Save here sets it where the file is gone,
  /// and where its read finds a file the tab holds no token to name by; any
  /// other classic write that holds no token sets it too, missing or not,
  /// except one that names a live session's version, by which the tab names
  /// its base with the hash of its text. It stands in for the token the tab
  /// lacks, so it goes with the tab to another path (a rename, a rename back,
  /// a promotion, a re-open): the file there is one the tab holds no token
  /// for either. A tab that holds a token beside it (a Save here the gate
  /// held keeps its tokens) names the file by that token and its base, and
  /// its writes do not create only. It stays through a Save here the gate
  /// holds or refuses and through any answer that names no file time. It ends
  /// only where the tab takes a token for the file (an accepted write, a
  /// load's install, a resolution's adoption, a live session's base with the
  /// file's time), where a 503 `write_unflushed` names the version a session
  /// holds the tab's text at, or where the person chooses Overwrite of a
  /// refusal that names the file's time, which its write then names. Not
  /// persisted.
  createOnly?: boolean;
  /// Structured recovery state for an open file whose backing path
  /// disappeared. Kept separate from `error` so the UI can offer
  /// Re-open / Find / Close instead of showing a raw OS error.
  fileMissing: FileMissingState | null;
  /// Whether the right-side inspector panel (file info: tags,
  /// backlinks, refs) is shown alongside the editor. Toggleable
  /// per tab; persisted in the URL hash.
  inspectorOpen: boolean;
  /// Whether the left-side outline pane is shown alongside the
  /// editor. Toggleable per tab; persisted in the URL hash.
  outlineOpen: boolean;
  /// Per-tab slides preview state. Stored on the tab so a reload can
  /// restore both "in preview" and the slide currently on screen.
  slidePreview?: SlidePreviewTabState;
  /// User-toggled "read mode" for this tab (the lamp in
  /// WikiStatusBar). Per-tab so multi-pane layouts can mix
  /// read/write without panes fighting over a global flag.
  /// Ephemeral; not serialized into the URL hash or session.json.
  readMode: boolean;
  /// Filesystem-level writability, sourced from the file response's
  /// `writable` field on each read. `false` forces the tab into
  /// read-only mode regardless of `readMode` and disables the lamp
  /// toggle so the user can't try to write a file the OS won't
  /// accept. The watcher refreshes this when permissions change.
  fsWritable: boolean;
  /// An external (non-self) write to this file's path landed on disk
  /// while the tab is open. The editor shows a dismissable "changed on
  /// disk" banner and does NOT auto-reload, so the caret never jumps to
  /// 1:1 mid-edit. Set by `flagExternalChange` from the watcher; cleared
  /// on reload (loadTabContent) or dismiss.
  /// Ephemeral - not serialized into the URL hash / session.json.
  externalChange?: boolean;
  /// A drawing's live session state for this tab, mirrored from state/sceneSync.svelte.ts while a session holds the tab. `state` drives save/autosave routing; `peers` counts the other windows on the same drawing. Undefined for a tab no session holds. Ephemeral - never serialized into the URL hash / session.json.
  doc?: DocTabState;
  /// Whether the floating style toolbar (top-left of the editor
  /// canvas) is mounted for this tab. The user's explicit show /
  /// hide preference from the tab menu (a layer above the hover-
  /// to-expand behavior), or null until they make one: the device's
  /// default then decides (`styleToolbarShown`). Per-tab so a "reading"
  /// tab can keep the chrome hidden while an adjacent editing tab shows it.
  styleToolbarOpen: boolean | null;
  /// Per-tab find-on-page state. Undefined until the first
  /// app.find.open command lands on the tab so tabs that never
  /// use Find stay free of the extra object. Persists across the
  /// Wysiwyg <-> Source mode toggle (same backing text); cleared
  /// on tab close along with the tab itself.
  find?: FindState;
  /// User-toggled syntax highlighting in source mode. Default true.
  /// Only meaningful when the tab is in source mode (markdown's
  /// wysiwyg surface does its own syntax painting). For text-kind
  /// tabs whose extension has no registered CodeMirror language
  /// pack the toggle is still surfaced but is effectively a no-op.
  /// Per-tab so a "reading" tab can read code with plain text and
  /// an adjacent "editing" tab can keep syntax on.
  syntaxHighlight: boolean;
  /// Visualize trailing spaces and tabs in the mounted editor. Per-tab
  /// because it is an inspection aid, not a document property.
  highlightTrailingWhitespace: boolean;
  /// Whether the user last asked this tab to collapse fenced code
  /// blocks. The mounted editor performs the actual folds.
  codeBlocksCollapsed: boolean;
  /// Last known caret position (doc offsets), persisted across the
  /// Wysiwyg <-> Source mode toggle and across page reloads via
  /// the URL-hash session. The active editor pushes updates here
  /// on every selection change; the editor that mounts next reads
  /// it once on first content apply to restore the caret.
  caret?: { from: number; to: number };
  /// Transient imperative caret command. A mounted editor snapshots
  /// `initialCaret` once and latches, so re-opening a kept-alive tab can't
  /// move the caret through the prop. `openInPane` sets a fresh object here
  /// on an explicit open; the FileEditorTab effect drives the live editor to
  /// it via `resetCaret`. Kept separate from `caret` (the live position
  /// written on every keystroke) so the consuming effect does not re-fire
  /// while typing. Never serialized (see serializeTab's field allowlist).
  caretCommand?: { from: number; to: number };
  /// Whether the file held no text at all, not even whitespace, when its
  /// content last loaded or a resolution took the disk's. Drives the
  /// empty-file auto-discard on close: an editable file is deleted on close
  /// only when it opened empty and the tab is clean and empty now, so a file
  /// that merely failed to load (non-empty on disk, shown blank) is never
  /// deleted. Set by loadTabContent; transient, never serialized.
  openedEmpty?: boolean;
  /// Per-tab inspector and outline widths so two file tabs side by
  /// side carry independent inspector/outline sizes. Fall back to
  /// `paneWidths.inspector` / `paneWidths.outline` when unset.
  inspectorWidth?: number;
  outlineWidth?: number;
};

export type FileMissingState = {
  path: string;
  fragment: string | null;
  /// Best guess at where the file moved to, populated by the
  /// missing-file suggest-reopen lookup. Set when a basename
  /// search returns a unique match at a different path; null
  /// when the lookup ran and found 0 or 2+ candidates (ambiguous
  /// - let the user use Find).
  suggestedPath?: string | null;
};

export type TerminalMetadata = {
  name: string;
  group: string;
};

export type TerminalSessionMetadata = TerminalMetadata & {
  spawnName: string | null;
  spawnGroup: string | null;
};

export type TerminalTab = {
  kind: "terminal";
  id: string;
  title: string;
  createdAt: number;
  broadcastEnabled: boolean;
  broadcastTargetIds: string[];
  /// Immutable spawn provenance from the authoritative attach prelude.
  /// Absence means the server genuinely does not know the value or this tab
  /// has not received an attach prelude yet.
  terminalEnvTabName?: string;
  terminalEnvTabGroup?: string;
  terminalEnvNamePromptDismissed?: boolean;
  terminalEnvPromptDismissedFor?: string;
  /// One local name/group draft and at most one proposal awaiting a server
  /// acknowledgement. Neither value is authoritative and neither is persisted.
  terminalMetadataDraft?: TerminalMetadata;
  terminalMetadataPending?: TerminalMetadata;
  terminalMetadataError?: string;
  terminalSessionId?: string;
  /// Private history-entry state. The CLI-open bit stays with this tab even
  /// after attach; restore uses the session id to decide whether to show a
  /// notice. Neither field enters a shared layout.
  cliCommandPending?: boolean;
  cliReloadNotice?: boolean;
  /// Spawn-derived submit identity from the server's latest `session` frame.
  /// Transient and replaced, including with `undefined`, on every attach so a
  /// restart or old server cannot leave stale agent identity on the tab.
  submitAgent?: SubmitAgent;
  controlledTerminal?: boolean;
  terminalActivity?: boolean;
  /// Refines terminalActivity. True while output is actively ARRIVING at
  /// this unfocused terminal (the unseen-output dot PULSES); flips false
  /// once output stops but is still unseen (the dot goes SOLID). Cleared
  /// with terminalActivity when the user sees it.
  terminalActivityPulsing?: boolean;
  /// MESSAGE depth of this session's server-side write queue (Rich Prompt
  /// messages + `cs terminal write` teammate pokes share one FIFO; a gemini
  /// text+chord pair counts once). Drives the tab-strip badge and the idle
  /// prompt label. 0 is stored as undefined (truthiness renders like
  /// terminalActivity); never persisted -- every (re)attach re-syncs it from
  /// the WS `session` frame.
  queueDepth?: number;
  /// Terminal Details visibility and width, retained across reloads.
  inspectorOpen?: boolean;
  inspectorWidth?: number;
  /// Current server snapshot for this attached page. Never serialized.
  programStatus?: ProgramStatus;
  /// What runs in this terminal, as the server reads it: the `session` frame
  /// sets it for each attachment, a `program` frame of the same session and
  /// generation replaces it, and it is gone when the session ends. Never
  /// serialized.
  terminalProgram?: TerminalProgram;
  /// The tmux control-mode question the server has open on this session,
  /// shown as a banner over the terminal. Server-owned and never
  /// serialized: the `session` frame replaces it for each attachment.
  tmuxConsent?: TmuxConsent;
  /// The tmux pane this terminal shows, when its session is a pane of a
  /// tmux connection; from the `session` frame, never serialized. A window
  /// holding such a tab is a tmux window: Cmd+T asks tmux for a window and
  /// the close prompt offers Detach.
  tmuxPane?: TmuxPaneRef;
  /// The grid this tmux pane's host box can show, measured by its renderer
  /// and folded with the others over tmux's layout into the window size the
  /// page asks tmux for. Local to this window and never serialized.
  tmuxHostGrid?: { cols: number; rows: number };
  /// This terminal's own secret-masking choice: seeded from the preference
  /// and the window kind each time its shell spawns, then flipped by its
  /// toggle. Local to this window and never serialized, so a new terminal
  /// reads the rule again.
  secretMasking?: boolean;
  /// Set when this terminal's masker stopped working. Masking then stays off
  /// whatever asks for it, Privacy mode included, until its toggle is used
  /// again. The mark is that masker's: the component is drawn once however
  /// its tab moves, so a clone carries the mark to the same masker, and a
  /// terminal built again seeds it away with the masker it replaces. Local
  /// to this window and never serialized.
  secretMaskingFailed?: boolean;
  /// The ONE in-flight Rich Prompt message (submit is a no-op while set).
  /// Lives on the TAB, not the bubble component, so hiding/showing the
  /// bubble mid-pending keeps the state machine running. phase: "sent"
  /// (frame out, no ack yet) -> "queued" (server ack; depth = the ack's
  /// 1-based position) -> "delivered" (last write hit the PTY) | "rejected"
  /// (queue full) | "failed" (WS close / ack timeout / session end). Cancel/
  /// recall locks the composer in "recalling" until cancellation answers,
  /// the prompt is rejected, or delivery becomes uncertain ("failed"). A
  /// rejection preserves the saved text; queue and delivery frames leave
  /// recall pending. Cancellation adds two terminal phases the bubble
  /// consumes: "recalled" (the `prompt-cancelled` ack removed a still-queued
  /// message -- unlock + keep the
  /// draft text to edit + resubmit) | "drained" (the cancel raced a drain; the
  /// message already hit the PTY -- surface it, don't silently re-edit). The
  /// bubble's $effect consumes terminal phases and clears this field.
  pendingPrompt?: {
    id: string;
    phase: "sent" | "queued" | "recalling" | "delivered" | "rejected" | "failed" | "recalled" | "drained";
    depth?: number;
    /// Retained separately because recall may start from an empty composer.
    recallText?: string;
  };
  cwd?: string;
  seedInput?: string;
  /// One-shot fresh-session spawn overrides from `cs terminal new`. They are
  /// never serialized, and are cleared after the attach prelude establishes
  /// the server-owned session identity (env values may be sensitive).
  spawnCommand?: string;
  spawnEnv?: Record<string, string>;
  /// Shell profile id this tab was opened with (`GET /api/terminal/shells`).
  /// Unlike `spawnCommand` above this IS persisted: reopening a window must
  /// restore the tab on the shell the user picked, not silently fall back to
  /// the default profile. Absent means "the server's default".
  profile?: string;
  /// Transient marker for a freshly-created unnamed terminal's provisional
  /// `Terminal-N` label. The registry settlement returned by the attach
  /// prelude is authoritative. Never persisted.
  pendingGlobalName?: boolean;
  /// Rich Prompt per-terminal draft path (`<draftsDir>/<name>/draft.md`) backing
  /// the bubble: the draft.md IS the prompt text and the folder holds pasted
  /// media. Created lazily on first open; discarded on terminal close.
  /// Persisted (SerTab.rpd) so a window reload rebinds + the close cleanup
  /// targets the right draft (no leak).
  richPromptDraftPath?: string;
  /// Rich Prompt composer caret (doc offsets in the draft). The bubble's
  /// editor pushes updates here on every selection change; the editor that
  /// mounts next reads it once on first content apply (same restore dance
  /// as `FileTab.caret`). Persisted (SerTab.rpc) so a reload or a
  /// cross-window restore reopens the composer with the caret where the
  /// user left it.
  richPromptCaret?: { from: number; to: number };
  /// Rich Prompt bubble height in px from the user's drag-resize; unset is
  /// the default auto height. Persisted (SerTab.rph) so a restored bubble
  /// reopens at the size the user left it.
  richPromptHeight?: number;
  /// Broadcast group label. A group is a plain string, not an allocated
  /// resource: it "exists" iff >=1 terminal references it, and is
  /// implicitly destroyed when the last member closes. Defaults to
  /// "default" (via `terminalTabGroup`); change requires a restart so the
  /// SPA group and the server's per-session `tab_group` (set at spawn from
  /// the same value) never diverge. Scopes the Cmd+Shift+I client
  /// broadcast: input fans out only to same-group terminals.
  group?: string;
  /// Keyboard-protocol negotiation state (xterm modifyOtherKeys / kitty
  /// flags) the running program announced. Lives on the TAB, not the
  /// TerminalTab component, so it survives a component remount: a remount
  /// on reattach to a long-lived PTY would otherwise reset it to zero,
  /// and a long-lived agent never re-announces its protocol after the
  /// reconnect, so modified-Enter (Shift+Enter -> newline) falls through
  /// to a plain submit. A fresh answer validates the source generation;
  /// unknown or mismatched provenance resets the state before replay.
  /// A compact snapshot is serialized to the session hash (`kp`) so the
  /// state ALSO survives a page reload reattaching to a long-lived agent
  /// whose original negotiation has scrolled out of the reattach replay
  /// ring (the heap is gone on a reload, so the in-memory copy cannot
  /// help; the replay would only re-establish a still-recent negotiation).
  keyboardProtocol?: TerminalKeyboardProtocolState;
  /// Session generation that owns the snapshot, paired with terminalSessionId.
  keyboardProtocolGeneration?: number;
  /// Set iff this is a Team Work LEAD terminal with the spawn-agents dialog
  /// open over it (New team, pre-Bootstrap). Holds the live config draft so a
  /// window reload reopens the dialog over the restored lead terminal with
  /// exactly what the user was editing. Seeded in `createTeamWorkLeadTerminal`,
  /// mirrored from the dialog on every edit, cleared on Bootstrap (the terminal
  /// becomes a committed lead), and gone with the tab on Cancel. Serialized as
  /// `SerTab.twk` in the per-window session payload ONLY (never the shareable
  /// URL hash) since a member's `env` can carry secrets.
  teamWorkPending?: TeamDialogConfig;
};

export type GraphFilters = {
  link: boolean;
  tag: boolean;
  mention: boolean;
  language: boolean;
  img: boolean;
  folder: boolean;
  /// FileBucket toggles: the markdown and source chips hide the file
  /// nodes the shared `fileBucket` (state/kinds.ts) puts in each bucket.
  markdown: boolean;
  source: boolean;
};

export type GraphTab = {
  kind: "graph";
  id: string;
  title: string;
  /// Hops of references the selected file, tag, mention or contact
  /// reveals. A selected directory's depth is not kept here: it is how far
  /// `expanded` opens the tree below it.
  depth: number;
  /// The directories that are opened, by workspace-relative path
  /// (double-click a directory, or move the depth with one selected); the
  /// root ("") is always opened. Serialized so the tree survives a window
  /// reload (File Browser parity).
  expanded: Record<string, boolean>;
  filters: GraphFilters;
  inspectorOpen: boolean;
  pendingSelectId: string | null;
  /// Live selection state. `selectedNodeId` is the graph node id the
  /// user clicked (kept here, not just in `GraphPanel.svelte`'s component
  /// state, so the tab title can peek it from outside the panel).
  /// `selectedNodeLabel` is the human-readable label cached at click time
  /// so the tab strip can render the title before graph data finishes
  /// reloading on restore.
  selectedNodeId?: string | null;
  selectedNodeLabel?: string | null;
  /// Per-tab inspector width. Falls back to `paneWidths.graph` when unset.
  inspectorWidth?: number;
};

export type BrowserTab = {
  directory?: string;
  browserSort?: "name" | "kind" | "size" | "modified";
  browserDescending?: boolean;
  kind: "browser";
  id: string;
  title: string;
  inspectorOpen: boolean;
  /// Per-tab view state so two File Browser tabs in the same pane don't
  /// share selection / scroll / expansion via module-level singletons.
  /// Populated by `FileBrowserSurface.svelte` on tab activate and
  /// snapshot-back on deactivate.
  selected?: string | null;
  /// Multi-selection set (FB capabilities: shift/cmd-click, shift+arrows,
  /// cmd+A, rubber-band). Per-tab alongside `selected` (the active
  /// cursor) so selecting in one File Browser tab does not leak into
  /// another. Unset / empty means a single-entry (or no) selection.
  selectedPaths?: string[];
  showWorkspace?: boolean;
  expanded?: string[];
  scroll?: number;
  /// Per-tab inspector width so two FB tabs can carry different inspector
  /// sizes. Falls back to `paneWidths.browser` when unset.
  inspectorWidth?: number;
};

/// Dashboard surface and its persisted carousel/inspector state.
export type DashboardTab = {
  /// The selected indexing directory opens Details; null means closed.
  indexingSelectedId?: string | null;
  /// Explicit expansion priorities and collapses in the Search overview.
  indexingExpanded?: string[];
  indexingCollapsed?: string[];
  inspectorWidth?: number;
  kind: "dashboard";
  id: string;
  title: string;
  /// Persisted carousel slide index so a reload restores the user to the
  /// slide they were last on. 0 is Workspace; 1 is Search (the Indexing
  /// graph); 2 is About; 3 is Metrics. These stable ids match
  /// `DASHBOARD_SLOT_LABELS`; display order is `DASHBOARD_SLOT_ORDER`.
  /// The carousel's play/pause is server-persisted so the auto-rotate
  /// preference survives a reload independently.
  carouselSlide?: number;
  /// Slide indices the user switched off via the Dashboard tab's
  /// right-click menu. Disabled slots are skipped in auto-rotation and
  /// hidden from the pagination dots. Absent / empty means all slots are
  /// enabled (the default); at least one slot always stays enabled
  /// (enforced in `toggleDashboardSlot`).
  disabledSlots?: number[];
  /// Whether this tab's carousel auto-rotates. Absent / true = on (the
  /// default); `cs dashboard --carousel-off` creates the tab with this
  /// false. Distinct from the global `empty_pane_carousel_cycling`
  /// preference: a per-tab opt-out so one static dashboard does not stop
  /// every dashboard from rotating.
  autoRotate?: boolean;
};

/// Local extension surface. The authenticated entry URL deliberately does not
/// live on the tab: URL hashes and session blobs persist this object, while the
/// credential stays only in the process-fetched extension catalog.
export type ExtensionTab = {
  kind: "extension";
  id: string;
  title: string;
  extensionId: string;
};

/// VNC client tab backed by `chan-server`'s `/api/vnc/ws` bridge. Passwords
/// are never stored on the tab or persisted to layouts.
export type VncTab = {
  kind: "vnc";
  id: string;
  title: string;
  target: VncTarget;
  scaleMode: "fit" | "actual";
  viewOnly: boolean;
  keyBarOpen: boolean;
};

export type OpenVncOptions = {
  title?: string;
  side?: PaneSide;
  focus?: boolean;
  scaleMode?: "fit" | "actual";
  viewOnly?: boolean;
  keyBarOpen?: boolean;
};

/// Stable slot ids are persisted in layouts and accepted by cs. Display order
/// is separate so inserting a page does not reinterpret saved cursors.
export const DASHBOARD_SLOT_LABELS = ["Workspace", "Search", "About", "Metrics"] as const;
export const DASHBOARD_SLOT_ORDER = [3, 0, 1, 2] as const;
export const DASHBOARD_METRICS_SLIDE = 3;
export const DASHBOARD_SLOT_COUNT = DASHBOARD_SLOT_LABELS.length;
export const DASHBOARD_MAX_RESTORED_DIRECTORIES = 256;
const DASHBOARD_RESTORED_DIRECTORY_BYTES = 1024;
const DASHBOARD_RESTORED_QUERY_BYTES = 32 * 1024;

type DashboardSlotSet = { readonly disabledSlots?: readonly number[] };

export function dashboardSlotAvailable(i: number): boolean {
  return i >= 0 && i < DASHBOARD_SLOT_COUNT && (windowCaps.workspace || i >= 2);
}

export function dashboardSlotEnabled(slots: DashboardSlotSet, i: number): boolean {
  return dashboardSlotAvailable(i) && !(slots.disabledSlots ?? []).includes(i);
}

export function toggleDashboardSlot(tab: DashboardTab, i: number): void {
  if (!dashboardSlotAvailable(i)) return;
  const disabled = new Set(tab.disabledSlots ?? []);
  if (disabled.has(i)) {
    disabled.delete(i);
  } else {
    if (DASHBOARD_SLOT_ORDER.filter((slot) => dashboardSlotEnabled(tab, slot)).length <= 1) return;
    disabled.add(i);
  }
  const next = [...disabled].sort((a, b) => a - b);
  tab.disabledSlots = next.length > 0 ? next : undefined;
}

export function firstEnabledSlot(slots: DashboardSlotSet): number {
  return DASHBOARD_SLOT_ORDER.find((i) => dashboardSlotEnabled(slots, i)) ?? DASHBOARD_METRICS_SLIDE;
}

function walkDashboardSlot(slots: DashboardSlotSet, from: number, direction: number): number {
  const start = DASHBOARD_SLOT_ORDER.indexOf(from as (typeof DASHBOARD_SLOT_ORDER)[number]);
  for (let step = 1; step <= DASHBOARD_SLOT_COUNT; step++) {
    const i = DASHBOARD_SLOT_ORDER[(start + direction * step + DASHBOARD_SLOT_COUNT * 2) % DASHBOARD_SLOT_COUNT];
    if (dashboardSlotEnabled(slots, i)) return i;
  }
  return firstEnabledSlot(slots);
}

export function nextEnabledSlot(slots: DashboardSlotSet, from: number): number {
  return walkDashboardSlot(slots, from, 1);
}

export function prevEnabledSlot(slots: DashboardSlotSet, from: number): number {
  return walkDashboardSlot(slots, from, -1);
}

export type Tab =
  | FileTab
  | TerminalTab
  | GraphTab
  | BrowserTab
  | DashboardTab
  | ExtensionTab
  | VncTab;

type ClosedTab = {
  paneId: string;
  side: PaneSide;
  tab: Tab;
  /// The close left this draft's file where it was, because the buffer was
  /// not the file or because the close ran no draft flow, so the reopen opens
  /// that draft rather than a new one.
  keptDraft: boolean;
  /// The tab's last read had failed, so its buffer holds at most the bytes
  /// that had arrived. The copy kept here cannot say so: the failure is kept
  /// beside the tab, and the close clears it.
  readFailed: boolean;
};

/// Middle-elision for tab strip titles. Targets a 15-code-point cap as
/// `head[..]tail` (6 + 4 + 5). The bias toward the tail keeps extensions
/// visible for the common cases (`.md`, `.ts`, `.svelte`, `.json`).
///
/// Counts code points via `Array.from` so a surrogate pair never splits
/// in the middle (emoji, CJK supplementary, etc.). Strings <= 15 code
/// points render as-is; the dirty marker (filled circle) lives outside
/// the label string in the tab strip render so the rule applies cleanly
/// to the visible name only.
///
/// Callers that present the truncated label should keep the full
/// untruncated value in the surrounding `title="..."` HTML attribute
/// (typically via `tabTooltip()`) so hover reveals it.
export const TAB_TITLE_MAX_LENGTH = 15;
const TAB_TITLE_HEAD = 6;
const TAB_TITLE_TAIL = 5;
const TAB_TITLE_ELLIPSIS = "[..]";

export function truncateTabTitle(label: string): string {
  const chars = Array.from(label);
  if (chars.length <= TAB_TITLE_MAX_LENGTH) return label;
  const head = chars.slice(0, TAB_TITLE_HEAD).join("");
  const tail = chars.slice(-TAB_TITLE_TAIL).join("");
  return `${head}${TAB_TITLE_ELLIPSIS}${tail}`;
}

/// Title for a Graph tab: the selected node's label (basename for files
/// and directories, `#tag` for tags, `@@name` for mentions) after the
/// title's `path=` prefix, and `tab.title` itself with nothing selected.
/// A title without an `=` renders the bare label.
export function graphTabLabel(t: GraphTab): string {
  const label = t.selectedNodeLabel?.trim();
  if (!label) return t.title;
  const equalsAt = t.title.indexOf("=");
  if (equalsAt <= 0) return label;
  return `${t.title.slice(0, equalsAt)}=${label}`;
}

/// Optional context for `browserTabLabel`. `workspaceName` is the
/// display name to render when the tab points at the workspace root
/// (no selection, or a file directly under root). `selectedIsDir`
/// disambiguates "the user clicked a directory row" vs "the user
/// clicked a file row" when the path string alone is ambiguous;
/// when omitted, a trailing slash on `selected` is the fallback
/// signal.
export type BrowserLabelCtx = {
  workspaceName?: string;
  selectedIsDir?: boolean;
};

/// Short display label for a tab - the file's basename so the tab
/// strip stays scannable even when paths are deeply nested. The
/// full path is reachable via `tabTooltip` for disambiguation.
export function tabLabel(t: Tab, ctx?: BrowserLabelCtx): string {
  if (t.kind === "terminal") return tmuxPaneName(t) ?? terminalTabName(t);
  if (t.kind === "graph") return graphTabLabel(t);
  if (t.kind === "browser") return browserTabLabel(t, ctx);
  if (t.kind === "dashboard") return t.title;
  if (t.kind === "extension") return t.title;
  if (t.kind === "vnc") return privacy.enabled ? "VNC" : t.title;
  const p = t.path;
  if (!p) return p;
  return basename(p);
}

/// Files tab title is always a directory. File selection shows the
/// parent dir; directory selection shows that dir; no selection or
/// selection at workspace root shows the workspace display name.
/// Trailing slash is always rendered so the tab strip is unambiguous.
/// `ctx.workspaceName` is the display name for the workspace root
/// case; when absent, falls back to the tab's own `title` (default
/// `Files`) so unit tests that don't wire workspace context still work.
export function browserTabLabel(t: BrowserTab, ctx?: BrowserLabelCtx): string {
  const workspaceName = ctx?.workspaceName?.trim();
  const rootName = workspaceName || t.title;
  if (t.directory !== undefined) {
    const name = t.directory.split("/").filter(Boolean).at(-1);
    return `${name || rootName}/`;
  }
  const selected = t.selected?.trim();
  if (!selected) return `${rootName}/`;
  const trailing = selected.endsWith("/");
  const cleaned = selected.replace(/\/+$/, "");
  if (!cleaned) return `${rootName}/`;
  const isDir = ctx?.selectedIsDir ?? trailing;
  const lastSlash = cleaned.lastIndexOf("/");
  if (isDir) {
    const dirName = lastSlash < 0 ? cleaned : cleaned.slice(lastSlash + 1);
    return `${dirName}/`;
  }
  if (lastSlash < 0) return `${rootName}/`;
  const parent = cleaned.slice(0, lastSlash);
  const parentSlash = parent.lastIndexOf("/");
  const parentName = parentSlash < 0 ? parent : parent.slice(parentSlash + 1);
  return `${parentName}/`;
}

/// Pane-local display label. Most tabs keep the basename. Duplicate
/// basenames collapse the group's shared prefix/suffix directories
/// and show only the shortest divergent ancestor; deeper divergent
/// tails render as `x/[...]/foo.md` to preserve tab-strip width.
export function tabLabelInPane(
  t: Tab,
  siblings: Tab[],
  ctx?: BrowserLabelCtx,
): string {
  if (t.kind !== "file") return tabLabel(t, ctx);
  const base = tabLabel(t);
  const duplicates = siblings.filter(
    (candidate): candidate is FileTab =>
      candidate.kind === "file" && tabLabel(candidate) === base,
  );
  if (duplicates.length <= 1) return base;

  const dirsById = new Map(
    // The directories as a person reads them: a draft's own component holds
    // its mark and lifetime id.
    duplicates.map((d) => [d.id, displayPath(d.path).split("/").slice(0, -1)]),
  );
  const dirGroups = [...dirsById.values()];
  const prefixLen = commonPrefixLength(dirGroups);
  const suffixLen = commonSuffixLength(
    dirGroups.map((dirs) => dirs.slice(prefixLen)),
  );
  const targetDirs = dirsById.get(t.id) ?? [];
  const end = suffixLen > 0 ? targetDirs.length - suffixLen : targetDirs.length;
  const unique = targetDirs.slice(prefixLen, end);
  if (unique.length === 0) return displayPath(t.path);
  if (unique.length === 1) return `${unique[0]}/${base}`;
  return `${unique[0]}/[...]/${base}`;
}

function commonPrefixLength(groups: string[][]): number {
  if (groups.length === 0) return 0;
  const max = Math.min(...groups.map((g) => g.length));
  let i = 0;
  for (; i < max; i++) {
    const value = groups[0]![i];
    if (!groups.every((g) => g[i] === value)) break;
  }
  return i;
}

function commonSuffixLength(groups: string[][]): number {
  if (groups.length === 0) return 0;
  const max = Math.min(...groups.map((g) => g.length));
  let i = 0;
  for (; i < max; i++) {
    const value = groups[0]![groups[0]!.length - 1 - i];
    if (!groups.every((g) => g[g.length - 1 - i] === value)) break;
  }
  return i;
}

/// Full path for a tab. Used as the tab's title attribute so two
/// files with the same basename in different directories can still be
/// told apart on hover.
export function tabTooltip(t: Tab): string {
  if (t.kind === "terminal") {
    const name = terminalTabName(t);
    const status = t.programStatus;
    if (!status) return name;
    const winner = programVisual(status).attention ?? [...status.records].sort((a, b) => b.update_order - a.update_order)[0];
    return winner ? `${name}: ${programSummary(winner, status)}` : name;
  }
  if (t.kind === "graph") {
    // Surface the selected node's id, so hover disambiguates two Graph
    // tabs whose labels collide (`index.md` in different directories).
    return t.selectedNodeId ? `Graph: ${t.selectedNodeId}` : "Graph: workspace";
  }
  if (t.kind === "browser") {
    // Surface the per-tab selection so hover disambiguates two Files
    // tabs whose basenames collide (e.g. `index.md` in different dirs).
    return t.selected ? `File Browser: ${t.selected}` : "File Browser";
  }
  if (t.kind === "dashboard") return t.title;
  if (t.kind === "extension") return `${t.title} (${t.extensionId})`;
  if (t.kind === "vnc") return privacy.enabled ? "VNC" : vncTargetUri(t.target);
  // A draft's tab is named as a person reads it, never by its client path.
  return displayPath(t.path);
}

export function terminalTabName(t: TerminalTab): string {
  return t.title.trim() || "Terminal";
}

/// What tmux calls the pane a terminal tab shows, which is how a tmux pane is
/// labelled: its foreground command, never a title its shell set. The
/// tab's own name is the session's tab name, which the server keeps unique,
/// so two panes tmux calls the same differ there by a suffix that says
/// nothing about either pane. Null for any other tab, and for a pane the
/// roster has not named.
export function tmuxPaneName(t: TerminalTab): string | null {
  if (!t.tmuxPane || !t.terminalSessionId) return null;
  const entry = terminalRoster.find((e) => e.id === t.terminalSessionId);
  return entry?.tmux_name?.trim() || null;
}

export const DEFAULT_TERMINAL_GROUP = "default";

/// The tab's broadcast group, normalized. An empty / unset group is
/// "default", so a brand-new terminal always belongs to a group and the
/// `"default"` string is never special-cased in code.
export function terminalTabGroup(t: TerminalTab): string {
  return t.group?.trim() || DEFAULT_TERMINAL_GROUP;
}

export function normalizeTerminalMetadata(
  name: string,
  group: string | null | undefined,
): TerminalMetadata {
  return {
    name: name.trim() || "Terminal",
    group: group?.trim() || DEFAULT_TERMINAL_GROUP,
  };
}

export function currentTerminalMetadata(tab: TerminalTab): TerminalMetadata {
  return {
    name: terminalTabName(tab),
    group: terminalTabGroup(tab),
  };
}

export function terminalMetadataDraft(tab: TerminalTab): TerminalMetadata {
  return tab.terminalMetadataDraft ?? currentTerminalMetadata(tab);
}

export function setTerminalMetadataDraft(
  tab: TerminalTab,
  name: string,
  group: string | null | undefined,
): void {
  tab.terminalMetadataDraft = { name, group: group ?? "" };
  tab.terminalMetadataError = undefined;
}

/// Apply an authoritative broadcast group to the tab mirror. A blank value
/// normalizes to `default` so every local broadcast decision has a group.
export function setTerminalGroup(t: TerminalTab, group: string): void {
  t.group = group.trim() || DEFAULT_TERMINAL_GROUP;
}

const exitedTerminalIdentities = new WeakMap<TerminalTab, readonly [string, number | undefined]>();

/// Native close compares the same exited slot before and after its Exit frame.
/// Only that exact tab's recorded incarnation survives the clear; it is not a
/// live session and is never serialized or used to reconnect. A restored tab
/// can exit before its Session prelude; its absent generation stays absent.
export function terminalCloseIdentity(tab: TerminalTab): readonly [string | undefined, number | undefined] {
  if (tab.terminalSessionId === undefined && tab.keyboardProtocolGeneration === undefined) {
    const exited = exitedTerminalIdentities.get(tab);
    if (exited) return exited;
  }
  return [tab.terminalSessionId, tab.keyboardProtocolGeneration];
}

/// Return the tab's keyboard-protocol state, lazily creating it on first
/// use. `fresh` resets it in place and drops its generation when the caller
/// cannot prove it belongs to the current session. A proven reattach keeps
/// the program's negotiated modes across a component remount. See the
/// `keyboardProtocol` field on `TerminalTab`.
export function ensureTerminalKeyboardProtocol(
  tab: TerminalTab,
  fresh: boolean,
): TerminalKeyboardProtocolState {
  if (fresh || !tab.keyboardProtocol) {
    exitedTerminalIdentities.delete(tab);
    tab.keyboardProtocolGeneration = undefined;
  }
  if (!tab.keyboardProtocol) {
    tab.keyboardProtocol = createTerminalKeyboardProtocolState();
  } else if (fresh) {
    resetTerminalKeyboardProtocolState(tab.keyboardProtocol);
  }
  return tab.keyboardProtocol;
}

/// Whether a cached keyboard generation is exactly representable and nonnegative.
export function isTerminalKeyboardProtocolGeneration(generation: unknown): generation is number {
  return typeof generation === "number" && Number.isSafeInteger(generation) && generation >= 0;
}

/// Bind the keyboard snapshot to the generation confirmed by a session answer.
export function setTerminalKeyboardProtocolGeneration(tab: TerminalTab, generation: number): void {
  exitedTerminalIdentities.delete(tab);
  tab.keyboardProtocolGeneration = isTerminalKeyboardProtocolGeneration(generation)
    ? generation : undefined;
}

/// Walks `state.nodes` defensively because this runs from component teardown
/// too: `registerTerminalMetadataSink`'s unregister fires inside the Svelte
/// batch that a split commits, and Svelte serves a torn-down branch the
/// PRE-batch value of every source. A node added by the same batch (the new
/// pane and its split) therefore reads back as `undefined` while `ownKeys`
/// still lists it, so `Object.values` hands out holes. Skipping them observes
/// the layout as it was when the effect was alive, which is what the teardown
/// wants; throwing on the hole aborts the flush mid-render and wedges the
/// window.
function terminalTabsIn(state: LayoutState): TerminalTab[] {
  const out: TerminalTab[] = [];
  for (const node of Object.values(state.nodes)) {
    if (!node || node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "terminal") out.push(tab);
    }
  }
  return out;
}

function nextTerminalTitle(state: LayoutState = layout): string {
  let max = 0;
  for (const tab of terminalTabsIn(state)) {
    const title = terminalTabName(tab);
    const match = /^Terminal(?:-(\d+))?$/.exec(title);
    if (!match) continue;
    const n = match[1] ? Number(match[1]) : 1;
    if (Number.isInteger(n) && n > max) max = n;
  }
  return `Terminal-${max + 1}`;
}

/// Replace a local creation placeholder with a server-provided proposal. The
/// terminal registry still settles the final name and the attach prelude
/// replaces this value. A failed fetch leaves the placeholder in place.
export async function applyGlobalTerminalName(tab: TerminalTab): Promise<void> {
  try {
    const name = (await api.terminalNextName()).trim();
    if (!name) return;
    // Mutate the tab from the layout on screen, NOT the passed reference. A
    // tab object pushed into `$state` is only reactive through its Svelte
    // proxy; writing `tab.title` on the original (pre-push) object updates
    // the data but never re-renders the name. Re-find the proxy by id (this
    // also covers the tab being closed / moved out mid-fetch -> not found ->
    // skip). While Hybrid Nav is up the screen shows its draft, the only tree
    // that holds a staged terminal.
    const shown = terminalTabsIn(activeLayout()).find((t) => t.id === tab.id);
    if (!shown) return;
    shown.title = name;
  } catch {
    // Keep the local placeholder name; the global counter is a nicety, not a
    // correctness requirement.
  }
}

/// Each pane (Hybrid in user-facing copy) has two tab sides. Side A
/// uses `tabs` / `activeTabId` fields; side B uses
/// `bTabs` / `bActiveTabId`. `side` selects which tab strip and active
/// content the user is currently looking at.
export type HybridTheme = "dark" | "light";
export type PaneSide = "a" | "b";
export type TabDestination = {
  paneId?: string | null;
  side?: PaneSide | null;
};
export type ResolvedTabDestination = {
  paneId: string;
  side: PaneSide;
};

export type Pane = {
  id: string;
  tabs: Tab[];
  activeTabId: string | null;
  bTabs?: Tab[];
  bActiveTabId?: string | null;
  side?: PaneSide;
  /// Visible-side theme override (`undefined` = follow global).
  theme?: HybridTheme;
};

export function paneSide(p: Pane): PaneSide {
  return p.side === "b" ? "b" : "a";
}

export function oppositePaneSide(side: PaneSide): PaneSide {
  return side === "a" ? "b" : "a";
}

export function paneTabs(p: Pane, side: PaneSide = paneSide(p)): Tab[] {
  return side === "b" ? (p.bTabs ?? []) : p.tabs;
}

function mutablePaneTabs(p: Pane, side: PaneSide = paneSide(p)): Tab[] {
  if (side === "b") {
    if (!p.bTabs) p.bTabs = [];
    return p.bTabs;
  }
  return p.tabs;
}

export function paneActiveTabId(
  p: Pane,
  side: PaneSide = paneSide(p),
): string | null {
  return side === "b" ? (p.bActiveTabId ?? null) : p.activeTabId;
}

function setPaneActiveTabId(
  p: Pane,
  tabId: string | null,
  side: PaneSide = paneSide(p),
): void {
  if (side === "b") p.bActiveTabId = tabId;
  else p.activeTabId = tabId;
}

function placeCreatedTab(p: Pane, side: PaneSide, tabId: string, focus = true): void {
  if (focus) {
    setPaneActiveTabId(p, tabId, side);
    p.side = side;
    layout.activePaneId = p.id;
  } else if (!paneActiveTabId(p, side)) {
    setPaneActiveTabId(p, tabId, side);
    if (!paneActiveTabId(p, paneSide(p))) p.side = side;
  }
}

export function activeTabInPane(p: Pane, side: PaneSide = paneSide(p)): Tab | null {
  const activeId = paneActiveTabId(p, side);
  if (!activeId) return null;
  return paneTabs(p, side).find((tab) => tab.id === activeId) ?? null;
}

export function allPaneTabs(p: Pane): Tab[] {
  return [...p.tabs, ...(p.bTabs ?? [])];
}

type PaneTabOrderEntry = {
  side: PaneSide;
  tab: Tab;
};

/// Stable whole-Hybrid tab order: side A in strip order, then side B in strip
/// order. Tab rotation wraps across this combined list.
function paneTabOrder(p: Pane): PaneTabOrderEntry[] {
  return [
    ...paneTabs(p, "a").map((tab) => ({ side: "a" as const, tab })),
    ...paneTabs(p, "b").map((tab) => ({ side: "b" as const, tab })),
  ];
}

function paneHasAnyTabs(p: Pane): boolean {
  return p.tabs.length > 0 || (p.bTabs?.length ?? 0) > 0;
}

function findTabInPane(
  p: Pane,
  tabId: string,
  side?: PaneSide,
): { side: PaneSide; tabs: Tab[]; index: number; tab: Tab } | null {
  if (!side || side === "a") {
    const aIndex = p.tabs.findIndex((tab) => tab.id === tabId);
    if (aIndex >= 0) {
      return { side: "a", tabs: p.tabs, index: aIndex, tab: p.tabs[aIndex]! };
    }
  }
  if (!side || side === "b") {
    const bTabs = p.bTabs ?? [];
    const bIndex = bTabs.findIndex((tab) => tab.id === tabId);
    if (bIndex >= 0) {
      return { side: "b", tabs: bTabs, index: bIndex, tab: bTabs[bIndex]! };
    }
  }
  return null;
}

export type FocusColor = "blue" | "orange" | "green" | "pink" | "grey";

export type Split = {
  id: string;
  kind: "split";
  direction: "row" | "column";
  /// children IDs from `nodes` map.
  a: string;
  b: string;
  /// Fraction of the split's main-axis length given to child `a`.
  /// Range (0..1); 0.5 is even. Updated live by the divider drag in
  /// Workspace.svelte and persisted in the URL hash.
  ratio: number;
};

export type LeafNode = Pane & { kind: "leaf" };
export type SplitNode = Split;
export type Node = LeafNode | SplitNode;

export const layout = $state<{
  rootId: string;
  nodes: Record<string, Node>;
  activePaneId: string;
  focusColor: FocusColor;
}>(
  (() => {
    const pane: LeafNode = {
      kind: "leaf",
      id: id("pane"),
      tabs: [],
      activeTabId: null,
    };
    return {
      rootId: pane.id,
      nodes: { [pane.id]: pane },
      activePaneId: pane.id,
      focusColor: "blue",
    };
  })(),
);

export type LayoutState = typeof layout;

/// Resolve an optional tab destination against the live layout. An omitted
/// pane or side uses the current active context. An explicit pane that is not
/// a live leaf refuses instead of redirecting the tab to the active pane.
export function resolveTabDestination(
  destination: TabDestination = {},
): ResolvedTabDestination | null {
  const paneId = destination.paneId ?? layout.activePaneId;
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  return {
    paneId,
    side: destination.side ?? paneSide(node),
  };
}

/// Staged spawn intent for Hybrid Nav spawn keys. The intent queues
/// here so the pane-mode "Enter commit / Esc discard" contract holds
/// for every keystroke; `commitPaneMode()` materializes it as part of
/// the seal. A second staging overwrites the first; Esc clears it
/// without spawning.
export type PaneModeSpawnKind = "terminal" | "browser" | "graph" | "dashboard";
export type PaneModeSpawnIntent = {
  kind: PaneModeSpawnKind;
  ctx: SpawnContext;
};
export type PaneModeDraftEditorKind = "draft" | "diagram";
export interface PaneModeStagedDraftEditor {
  id: string;
  paneId: string;
  side: PaneSide;
  kind: PaneModeDraftEditorKind;
}

/// What a transaction in a tmux window asks tmux for on Enter. tmux owns that
/// window's layout, so the draft only previews it: a split adds an empty pane
/// to the draft, and the commit leaves the live tree to the layout tmux
/// answers with.
export interface PaneModeTmux {
  /// The staged splits in order: the tmux pane each splits, and the session
  /// of the tab that shows it.
  splits: { sessionId: string; pane: string; horizontal: boolean }[];
  /// Draft splits whose divider moved.
  resized: string[];
}

export const paneMode = $state<{
  active: boolean;
  draft: LayoutState | null;
  spawnIntent: PaneModeSpawnIntent | null;
  stale: boolean;
  entryLayout: SerNode | null;
  pendingRemoteLayout: SerNode | null;
  /// Queue of "new draft editor" intents staged during the current
  /// pane-mode session. Materialized on Enter (commit); discarded on
  /// Esc (cancel). Each entry pins the target paneId at press time so
  /// later focus changes don't redirect materialization.
  stagedDraftEditors: PaneModeStagedDraftEditor[];
  /// Set when the mode was entered in a tmux window.
  tmux: PaneModeTmux | null;
}>({
  active: false,
  draft: null,
  spawnIntent: null,
  stale: false,
  entryLayout: null,
  pendingRemoteLayout: null,
  stagedDraftEditors: [],
  tmux: null,
});

type PaneModeSettledSink = (pendingRemoteLayout: SerNode | null) => void;
const paneModeSettledSinks = new Set<PaneModeSettledSink>();

/// Register work that must run only after Hybrid Nav's draft has either
/// committed or been discarded (entered, too: `enterPaneMode` also notifies,
/// since it replaces any prior draft). Returns the unregister function.
export function registerPaneModeSettledSink(
  sink: PaneModeSettledSink,
): () => void {
  paneModeSettledSinks.add(sink);
  return () => {
    paneModeSettledSinks.delete(sink);
  };
}

function notifyPaneModeSettled(pendingRemoteLayout: SerNode | null = null): void {
  for (const sink of paneModeSettledSinks) sink(pendingRemoteLayout);
}

/// Single-fire wobble bus. Each pane's entry holds a monotonic
/// counter; bumping it on a structural event (split / close /
/// pane-move) lets the Pane component re-trigger its CSS
/// animation by toggling the wobble class. Counters never reset
/// because the consumer only cares about the change, not the
/// value.
export const paneWobble = $state<{ versions: Record<string, number> }>({
  versions: {},
});

export function requestPaneWobble(paneId: string): void {
  if (!paneId) return;
  paneWobble.versions[paneId] = (paneWobble.versions[paneId] ?? 0) + 1;
}

/// Single-fire attention flash for the A/B side-toggle button. A close
/// shortcut on an empty visible side flips to the populated opposite side,
/// while the flash explains why the pane/window stays open.
export const paneSideToggleFlash = $state<{ versions: Record<string, number> }>({
  versions: {},
});

export function requestPaneSideToggleFlash(paneId: string): void {
  if (!paneId) return;
  paneSideToggleFlash.versions[paneId] =
    (paneSideToggleFlash.versions[paneId] ?? 0) + 1;
}

export function activeLayout(): LayoutState {
  return paneMode.active && paneMode.draft ? paneMode.draft : layout;
}

function pane(id: string): LeafNode {
  const n = layout.nodes[id];
  if (!n || n.kind !== "leaf") throw new Error(`not a pane: ${id}`);
  return n;
}

function leafPaneFrom(state: LayoutState, paneId: string): LeafNode | null {
  const n = state.nodes[paneId];
  return n && n.kind === "leaf" ? n : null;
}

/// The layout's pane `id` for a gesture that names the pane it was made in,
/// or null for a pane only Hybrid Nav's draft has: the window drew it, but
/// it is no pane of the layout's and holds nothing there to act on. Any
/// other id that is no pane throws, as `pane` does.
function paneUnlessDraftOnly(id: string): LeafNode | null {
  const draft = paneMode.active ? paneMode.draft : null;
  if (draft && leafPaneFrom(draft, id) && !leafPaneFrom(layout, id)) return null;
  return pane(id);
}

export function activePane(): LeafNode {
  const current = activeLayout();
  const n = current.nodes[current.activePaneId];
  if (!n || n.kind !== "leaf") throw new Error(`not a pane: ${current.activePaneId}`);
  return n;
}

const CLOSED_TAB_LIMIT = 20;
const recentlyClosedTabs = $state<ClosedTab[]>([]);
const localTabDrops = new Set<string>();

function tabDropKey(paneId: string, tabId: string, side?: PaneSide): string {
  return `${paneId}:${side ?? "*"}:${tabId}`;
}

export function markLocalTabDrop(
  fromPaneId: string,
  tabId: string,
  side?: PaneSide,
): void {
  localTabDrops.add(tabDropKey(fromPaneId, tabId, side));
}

function consumeLocalTabDrop(paneId: string, tabId: string, side?: PaneSide): boolean {
  const exact = side ? tabDropKey(paneId, tabId, side) : null;
  if (exact && localTabDrops.delete(exact)) return true;
  return localTabDrops.delete(tabDropKey(paneId, tabId));
}

export function shouldCloseTabAfterDragEnd(
  paneId: string,
  tabId: string,
  dropEffect: string | undefined,
  side?: PaneSide,
): boolean {
  // A cross-window drop that a target accepted (dropEffect === "move") leaves
  // the source tab still in this pane: remove it so the visual matches the
  // cross-window result. This applies to terminals: all standalone
  // terminal windows share one `/terminal` tenant (one PTY registry), so the
  // target window re-attached to this SAME live PTY by id - a true MOVE. The
  // source close is made PTY-preserving by the drag-end's `markTerminalMovingOut`
  // (the close-sink then skips the WS `close` frame), so the terminal leaves
  // here with its shell + history intact and reappears in the target with no
  // duplicate. If the source pane then becomes empty, the close-on-last-tab
  // watcher closes the window - correct (no empty terminal window).
  if (dropEffect !== "move") return false;
  const localDrop = consumeLocalTabDrop(paneId, tabId, side);
  // The pane is the one the drag began in, which the window drew: the
  // draft's while Hybrid Nav is up.
  const stillHere = tabNamedInPane(paneId, tabId, side) !== null;
  return stillHere && !localDrop;
}

/// Whether a closed tab can be reopened now: one is remembered, and Hybrid
/// Nav is not up (see `reopenClosedTab`).
export function canReopenClosedTab(): boolean {
  return recentlyClosedTabs.length > 0 && !paneMode.active;
}

export function clearRecentlyClosedTabsForTest(): void {
  recentlyClosedTabs.length = 0;
  localTabDrops.clear();
}

/// The local drops a source's dragend has not yet consumed, for tests.
export function localTabDropKeysForTest(): string[] {
  return [...localTabDrops];
}

/// A file tab a pump held is remembered as a tab opened to load, with none of its text, saved text, tokens, marks or lines (`emptiedForLoad`): its text was the pump's, and a reopen that replayed it would leave a tab no pump holds, whose classic save writes that text whole over the version the closed load named. Its reopen loads the file, which binds a pump, and that load's sweep takes the copy the closed tab left of what the server had not confirmed. Any other file tab is remembered with its buffer, which its reopen replays.
function rememberClosedTab(
  paneId: string,
  side: PaneSide,
  tab: Tab,
  keptDraft: boolean,
): void {
  const record = cloneTab(tab);
  if (record.kind === "file" && tab.kind === "file" && pumpedLoad(tab)) emptiedForLoad(record);
  recentlyClosedTabs.push({
    paneId,
    side,
    tab: record,
    keptDraft,
    readFailed: tab.kind === "file" && tabLoadFailures.has(tab.id),
  });
  if (recentlyClosedTabs.length > CLOSED_TAB_LIMIT) {
    const evicted = recentlyClosedTabs.splice(0, recentlyClosedTabs.length - CLOSED_TAB_LIMIT);
    for (const entry of evicted) forgetClosedTab(entry.tab);
  }
}

/// Leaves `record` as a file tab opened to load: what it shows (its path, mode, caret and panels) stays, and everything a load or a writer left on it goes. Its progress and its load error go as the load its reopen starts begins.
function emptiedForLoad(record: FileTab): void {
  record.content = "";
  record.saved = "";
  record.savedMtime = null;
  record.savedMtimeNs = null;
  record.authorityVersion = null;
  record.authorityEpoch = null;
  record.diskConflicted = false;
  record.diskConflictMtimeNs = undefined;
  record.diskConflictSide = undefined;
  record.loading = true;
  record.saveError = null;
  record.unresolvedLivePush = false;
  record.unresolvedLiveSave = false;
  record.refusedUnwritten = false;
  record.createOnly = false;
  record.fileMissing = null;
}

/// A closed tab that leaves the recently-closed stack is not coming back
/// under its id, unless it is open again or still in the stack: what the
/// page counted for it by id goes (`localEdits`, `renameCounts`).
function forgetClosedTab(tab: Tab): void {
  if (tab.kind === "file") overwritePending.delete(tab.tabLifetimeId);
  const tabId = tab.id;
  if (tabIdExists(tabId) || recentlyClosedTabs.some((entry) => entry.tab.id === tabId)) return;
  localEdits.delete(tabId);
  renameCounts.delete(tabId);
}

/// Reopen the tab closed last, where it was. Refused while Hybrid Nav is up,
/// with the closed tab still remembered for a reopen after the mode: the tab
/// would enter the layout under a draft that does not place it, so Enter
/// would drop it again with no close, or, where the layout has lost the
/// closed tab's pane, it would go into the draft's own pane and vanish with
/// the draft at Escape, its record already spent.
export function reopenClosedTab(byOp?: string): boolean {
  if (paneMode.active) return false;
  const last = recentlyClosedTabs.at(-1);
  if (!last) return false;
  const targetNode = layout.nodes[last.paneId];
  const target =
    targetNode && targetNode.kind === "leaf" ? targetNode : activePane();
  if (closeBarrierRefuses({ panes: [target.id] }, byOp)) return false;
  const entry = recentlyClosedTabs.pop()!;
  // A draft whose close discarded or promoted it, found its file missing or
  // followed the delete of its path has no file left there, so re-adding that
  // path would open a missing-file tab pointing at the just-deleted draft.
  // Mint a fresh draft and carry the closed buffer's content into it instead,
  // so a reopen restores the user's text. A draft the close kept still has
  // its file, and reopens by its path like any other file.
  if (isDraftTab(entry.tab) && !entry.keptDraft) {
    void recoverClosedDraft(target.id, entry.side, entry.tab, entry.readFailed);
    return true;
  }
  const tab = tabForReopen(entry.tab);
  if (tabIdExists(tab.id)) {
    tab.id = id(tab.kind === "terminal" ? "term" : "tab");
  }
  const side = entry.side;
  mutablePaneTabs(target, side).push(tab);
  setPaneActiveTabId(target, tab.id, side);
  target.side = side;
  layout.activePaneId = target.id;
  // The close retired the load that was running (`endTabLoad`), so a tab whose load never finished starts a new one. So does a tab a pump held, remembered as one opened to load (`rememberClosedTab`), and a kept draft whose last read failed: its buffer holds only the bytes that had arrived. A kept draft whose buffer was the file is replayed as it closed, unsaved text included, as any other file's tab no pump held is.
  if (tab.kind === "file" && (tab.loading || (entry.keptDraft && entry.readFailed))) {
    void loadTabContent(tab.id, tab.path);
  }
  return true;
}

/// Reopen a closed draft as a fresh draft. The original draft file no
/// longer exists (discarded or promoted during the close, or deleted before
/// it), so mint a new draft of the same kind (markdown or diagram) and seed
/// it with the closed buffer's content when that content is more than the
/// default seed and was the file: a load that had not finished and a read
/// that had failed (`readFailed`) each leave only the bytes that had
/// arrived. A drawing's text that does not parse is text the save refuses,
/// so no write carries it here either: it goes back as the new draft's
/// unsaved buffer, and the save's own check then says on the save line why
/// it is not written, so the draft's close asks before the text is thrown
/// away. Async: draft creation is a server round-trip, so reopenClosedTab
/// fires this and returns.
async function recoverClosedDraft(
  paneId: string,
  side: PaneSide,
  closed: FileTab,
  readFailed: boolean,
): Promise<void> {
  try {
    const diagram = isExcalidraw(closed.path);
    const { path } = diagram
      ? await api.createDiagram()
      : await api.createDraft();
    const seed = diagram ? NEW_DIAGRAM_SEED : NEW_DRAFT_SEED;
    const wasFile = !closed.loading && !readFailed;
    const carried = wasFile && closed.content.trim().length > 0 && closed.content !== seed;
    const unsavable = carried && diagram && validateJsonBuffer(closed.content) !== null;
    if (carried && !unsavable) {
      await api.write(path, closed.content);
    }
    // Lazy import to break the eager cyclic dependency with store.svelte
    // (see the import-site comment at the top of this module).
    const { noteDraftCreated } = await import("./store.svelte");
    await noteDraftCreated(path);
    const node = layout.nodes[paneId];
    const openPaneId = node && node.kind === "leaf" ? paneId : activePane().id;
    await openInPane(openPaneId, path, {
      side,
    });
    if (unsavable) {
      const at = tabsForPath(path)[0];
      const reopened = at ? liveFileTabById(at.tabId) : null;
      // Only over a load that gave the new draft's file: a tab that failed to
      // load holds no buffer to put the text over.
      if (reopened && !reopened.loading && !reopened.error) {
        reopened.content = closed.content;
        await performSave(reopened);
      }
    }
  } catch (err) {
    console.warn("[chan] reopen closed draft failed", err);
    notify(
      reportUncertainOutcome("Reopen draft", err, refreshDrafts) ??
        `Reopen draft failed: ${(err as Error).message}`,
    );
  }
}

function tabIdExists(tabId: string): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.id === tabId),
  );
}

/// A reopened tab is a NEW session over the same identity, so everything the
/// clone carries that belongs to the session that ended is stripped here.
/// The terminal's Rich Prompt draft folder is deleted by the close itself, so
/// carrying its path would rebind the bubble to a folder that is gone.
function tabForReopen(src: Tab): Tab {
  const tab = cloneTab(src);
  if (tab.kind === "terminal") {
    tab.cliCommandPending = undefined;
    tab.cliReloadNotice = undefined;
    tab.terminalSessionId = undefined;
    tab.keyboardProtocol = undefined;
    tab.keyboardProtocolGeneration = undefined;
    tab.submitAgent = undefined;
    tab.controlledTerminal = undefined;
    tab.terminalEnvTabName = undefined;
    tab.terminalEnvTabGroup = undefined;
    tab.terminalEnvNamePromptDismissed = undefined;
    tab.terminalEnvPromptDismissedFor = undefined;
    tab.terminalMetadataDraft = undefined;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = undefined;
    tab.richPromptDraftPath = undefined;
    tab.richPromptCaret = undefined;
    tab.tmuxConsent = undefined;
    tab.tmuxPane = undefined;
    tab.tmuxHostGrid = undefined;
    tab.secretMasking = undefined;
    tab.secretMaskingFailed = undefined;
    tab.pendingPrompt = undefined;
    tab.queueDepth = undefined;
    tab.programStatus = undefined;
    tab.terminalProgram = undefined;
    tab.terminalActivity = undefined;
    tab.terminalActivityPulsing = undefined;
    tab.teamWorkPending = undefined;
  }
  if (tab.kind === "file") {
    // The reopened tab is a new life even where it takes the closed tab's id
    // back, so what the closed life's recovery copy and close bookkeeping
    // were keyed by does not pass to it.
    const choice = overwritePending.get(tab.tabLifetimeId);
    tab.tabLifetimeId = newUuid();
    // A reopen replays the token the person adopted. An answer still on
    // the wire can settle that same choice even after the reopen.
    if (choice) {
      overwritePending.delete(choice.lifetime);
      choice.lifetime = tab.tabLifetimeId;
      overwritePending.set(choice.lifetime, choice);
    }
    tab.doc = undefined;
    tab.externalChange = undefined;
    // `openedEmpty` is a claim about what a load found on disk. A reopened
    // tab whose load had finished reads nothing: it replays the buffer the
    // close kept, and carrying the marker would let the next close delete a
    // file this tab never read, which after an auto-discard is a file
    // something else recreated. A reopened tab whose load had not finished
    // loads again, and that load sets the marker from what it finds.
    tab.openedEmpty = undefined;
    // The stop's line says to reopen the tab to edit it live again, and the
    // reopened tab is a new life no stop holds, so the line goes. So does a
    // follow's line: no follow carries on into the new life, so nothing
    // would take it off once the board is live again. A push the closed
    // life left in doubt is still in doubt, and the line says so, as
    // `withholdUnresolvedLiveSave` writes it on a tab no stop holds. Any
    // other line states what still holds of the file or the text, and stays.
    if (tab.saveError === BOARD_STOPPED_REASON) {
      tab.saveError = tab.unresolvedLivePush === true ? UNRESOLVED_LIVE_PUSH_REASON : null;
    }
    if (tab.saveError === BOARD_FOLLOW_REASON) {
      tab.saveError = tab.unresolvedLivePush === true ? UNRESOLVED_LIVE_PUSH_REASON : null;
    }
    // `loading` stays as the close found it. A finished load's buffer is
    // replayed as it is; a load that never finished left only the bytes that
    // had arrived, which are not the file, so `reopenClosedTab` loads the
    // file again.
  }
  return tab;
}

/// Ensure the named tab has a FindState attached and open it.
/// Called by the chan:command "app.find.open" handler. Idempotent:
/// reopening a bar that's already open just refocuses the input
/// (FindBar's mount effect handles that side).
export function openFind(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found) return;
  // Canvas mode has no text host for the find bar to mount into; the
  // whiteboard owns its own search. Opening find would set invisible
  // state, so no-op (source mode of the same file still finds).
  if (found.tab.mode === "canvas") return;
  if (!found.tab.find) found.tab.find = makeFindState();
  found.tab.find.open = true;
  found.tab.find.focusNonce += 1;
}

/// Close the find bar for the named tab. Leaves the query string
/// in place so reopening picks up where the user left off; the
/// matches array is cleared (FindBar's onDestroy already clears
/// the editor decorations).
export function closeFind(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found || !found.tab.find) return;
  found.tab.find.open = false;
  found.tab.find.matches = [];
  found.tab.find.currentIndex = -1;
  found.tab.find.truncated = false;
}

/// The find bar's writes to the tab's find state. The bar computes each value
/// (the rescan, the re-anchored index, the stepping) but the state is the
/// tab's, so it lands here rather than on the bar's prop.
export function setFindQuery(find: FindState, query: string): void {
  find.query = query;
}
export function setFindCaseSensitive(find: FindState, on: boolean): void {
  find.caseSensitive = on;
}
export function setFindResults(
  find: FindState,
  matches: FindRange[],
  currentIndex: number,
  truncated: boolean,
): void {
  find.matches = matches;
  find.currentIndex = currentIndex;
  find.truncated = truncated;
}
export function setFindCurrentIndex(find: FindState, index: number): void {
  find.currentIndex = index;
}

/// Active file tab of the focused pane, or null if the pane is
/// empty / its active tab isn't a file tab. Used by the host-
/// driven command bridge (App.svelte runCommand) so app.find.*
/// can target whichever tab the user is currently looking at
/// without each call site re-deriving the lookup.
export function activeFileTab(): FileTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "file") return null;
  return t;
}

export function activeTerminalTab(): TerminalTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "terminal") return null;
  return t;
}

export function activeGraphTab(): GraphTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "graph") return null;
  return t;
}

export function activeBrowserTab(): BrowserTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "browser") return null;
  return t;
}

export function activeDashboardTab(): DashboardTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "dashboard") return null;
  return t;
}

/// Flip `Group broadcast` for the active terminal: what the command and its
/// chord run, as the tab menu's row does on its own tab. No-op when the
/// active tab isn't a terminal.
export function toggleActiveTerminalBroadcastSelectAll(): void {
  const tab = activeTerminalTab();
  if (tab) toggleTerminalGroupBroadcast(tab);
}

/// Select-all / deselect-all for a terminal's whole broadcast GROUP, spanning
/// every window of the tenant (not just the local layout). Local same-group
/// tabs flip directly (self via broadcastEnabled, others via targets);
/// same-group terminals in OTHER windows flip via the server, which routes a
/// `terminal_broadcast` command to their owning window. "All on" is computed
/// across both so one click consistently fills or clears the group. Members
/// whose window no page holds are left out (see `crossWindowBroadcastMembers`):
/// nothing would flip them, so counting them would leave the group impossible
/// to clear. Backs the menu button and the Cmd+Shift+I chord.
export function toggleTerminalGroupBroadcast(tab: TerminalTab): void {
  const group = terminalTabGroup(tab);
  const localTargets = allTerminalTabs().filter(
    (t) => terminalTabGroup(t) === group,
  );
  const crossMembers = crossWindowBroadcastMembers(tab);
  if (localTargets.length === 0 && crossMembers.length === 0) return;
  const selected = new Set(terminalBroadcastMemberIds(tab));
  const localAllOn = localTargets.every((t) =>
    t.id === tab.id ? tab.broadcastEnabled : selected.has(t.id),
  );
  const crossAllOn = crossMembers.every((m) => m.broadcast);
  const select = !(localAllOn && crossAllOn);
  for (const target of localTargets) {
    if (target.id === tab.id) {
      setTerminalBroadcastEnabled(tab, select);
    } else {
      setTerminalBroadcastTarget(tab, target.id, select);
    }
  }
  for (const member of crossMembers) {
    void api.setTerminalSessionBroadcast(member.id, select);
  }
}

/// Set a local terminal's broadcast toggle by its live session id. This is
/// the `terminal_broadcast` window-command entry point: another window's
/// `Group broadcast` or per-row toggle reaches the owning window here, which
/// flips the matching tab so the normal `set-broadcast` sync + sign + fan run
/// unchanged. No-op when no local tab hosts that session.
export function setTerminalBroadcastBySession(sessionId: string, on: boolean): void {
  const tab = allTerminalTabs().find((t) => t.terminalSessionId === sessionId);
  if (tab) setTerminalBroadcastEnabled(tab, on);
}

/// Team Work lead-terminal factory. Spawns a fresh (normal) terminal in the
/// active pane and returns it. The New team flow uses the returned handle so the
/// Team dialog can delete the just-spawned terminal if the user cancels before
/// committing; the orchestrator delivers the lead's identity prompt through the
/// write queue (the lead is a normal terminal - no bubble).
export function createTeamWorkLeadTerminal(
  opts: OpenTerminalOptions = {},
): TerminalTab | null {
  const p = activePane();
  const tab = openTerminalInPane(p.id, opts);
  // Mark it as a pending Team Work lead carrying the dialog's initial config.
  // The dialog edits this draft in place (and a reload reopens the dialog from
  // it); see `TerminalTab.teamWorkPending`.
  if (tab) tab.teamWorkPending = defaultTeamConfig();
  return tab;
}

/// Locate the open Team Work spawn-agents dialog's lead terminal, if any: the
/// single terminal tab still flagged `teamWorkPending`. Returns the
/// `{leadTabId, leadPaneId}` the dialog reopens against, or null when no team
/// setup is in flight. Used on reload by `store.svelte.ts` to reopen the dialog
/// over the restored lead terminal (the tab ids regenerate on restore, so the
/// per-tab flag is the bridge back to the right pane + tab).
export function findTeamWorkPendingLead(): TeamDialogRequest | null {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "terminal" && tab.teamWorkPending) {
        return { leadTabId: tab.id, leadPaneId: node.id };
      }
    }
  }
  return null;
}

/// Read the live config draft for a Team Work lead terminal (the dialog seeds
/// its form from this on open / reload). Null when the request no longer maps
/// to a pending lead terminal.
export function teamWorkPendingConfig(
  req: TeamDialogRequest,
): TeamDialogConfig | null {
  return teamWorkLeadTab(req)?.teamWorkPending ?? null;
}

/// Mirror the dialog's live config draft onto its lead terminal so it rides the
/// session payload (`SerTab.twk`) and survives a reload. The dialog calls this
/// on every edit; the caller also schedules a session save.
export function setTeamWorkPendingConfig(
  req: TeamDialogRequest,
  config: TeamDialogConfig,
): void {
  const tab = teamWorkLeadTab(req);
  if (tab) tab.teamWorkPending = config;
}

/// Clear the pending-dialog flag once Team Work has bootstrapped: the lead
/// terminal becomes a committed lead and must no longer reopen the dialog on a
/// subsequent reload.
export function clearTeamWorkPending(req: TeamDialogRequest): void {
  const tab = teamWorkLeadTab(req);
  if (tab) tab.teamWorkPending = undefined;
}

/// Resolve a dialog request to its lead TerminalTab, or null if the pane/tab no
/// longer exists or isn't a terminal.
function teamWorkLeadTab(req: TeamDialogRequest): TerminalTab | null {
  const node = layout.nodes[req.leadPaneId];
  if (!node || node.kind !== "leaf") return null;
  const found = findTabInPane(node, req.leadTabId);
  return found?.tab.kind === "terminal" ? found.tab : null;
}

export type OpenTerminalOptions = {
  focus?: boolean;
  cwd?: string;
  seedInput?: string;
  spawnCommand?: string;
  spawnEnv?: Record<string, string>;
  title?: string;
  sessionId?: string;
  controlledTerminal?: boolean;
  group?: string;
  side?: PaneSide;
  /// Shell profile id for the new tab. Absent uses the server's default.
  profile?: string;
  /// The close op this open is a step of, which the close barrier lets
  /// through (`closeBarrierRefuses`).
  byOp?: string;
};

export function openTerminalInActivePane(opts: OpenTerminalOptions = {}): TerminalTab | null {
  return openTerminalInPane(activePane().id, opts);
}

export function openTerminalInPane(
  paneId: string,
  opts: OpenTerminalOptions = {},
): TerminalTab | null {
  if (closeBarrierRefuses({ panes: [paneId] }, opts.byOp)) return null;
  const p = layout.nodes[paneId];
  if (!p || p.kind !== "leaf") return null;
  const side = opts.side ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const cwd = opts.cwd?.trim();
  const seedInput = opts.seedInput?.trim();
  const spawnCommand = opts.spawnCommand?.trim();
  const spawnEnv =
    opts.spawnEnv && Object.keys(opts.spawnEnv).length > 0
      ? { ...opts.spawnEnv }
      : undefined;
  const title = opts.title?.trim();
  const group = opts.group?.trim();
  const tab: TerminalTab = {
    kind: "terminal",
    id: id("term"),
    // This is a creation proposal only. The attach prelude replaces it with
    // the registry-settled name before it becomes authoritative UI state.
    title: title || nextTerminalTitle(),
    createdAt: Date.now(),
    broadcastEnabled: false,
    broadcastTargetIds: [],
    terminalSessionId: opts.sessionId?.trim() || undefined,
    controlledTerminal: opts.controlledTerminal || undefined,
    cwd: cwd || undefined,
    seedInput: seedInput || undefined,
    spawnCommand: spawnCommand || undefined,
    spawnEnv,
    profile: opts.profile?.trim() || undefined,
    group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
  };
  if (lastMovedOut?.session === null) lastMovedOut = null;
  tabs.push(tab);
  placeCreatedTab(p, side, tab.id, opts.focus);
  // Mark an unnamed creation label as provisional. The server registry
  // settles it atomically with creation and the attach prelude replaces it.
  if (!title) {
    tab.pendingGlobalName = true;
  }
  return tab;
}

/// Re-attach payload for a session-preserving cross-window terminal MOVE.
/// Carried in the cross-window drag (CROSS_TAB_MIME) and consumed by
/// `reattachTerminalInPane`. All standalone terminal windows share one
/// `/terminal` tenant (one PTY registry), so the target window can attach to
/// this SAME live PTY by `terminalSessionId` instead of spawning a fresh
/// shell. The target's fresh terminal is empty, so its attach always replays
/// the session's full ring (like a reload); only the echo-dedupe cursor
/// travels with the move.
export type TerminalMovePayload = {
  terminalSessionId: string;
  title?: string;
  /// The moved shell's real CHAN_TAB_NAME (the source tab's env-name snapshot),
  /// so the target can tell whether a conflict-forced `-N` rename leaves the
  /// env stale and must surface the restart warning.
  terminalEnvTabName?: string;
  group?: string;
  cwd?: string;
  /// The source tab's session snapshot (`crossWindowTerminalSnapshot`), which
  /// carries everything a reload restores. Optional because the sending window
  /// may be an older build; absent, the fields above rebuild the shell alone.
  ser?: SerTab;
};

/// Re-attach a MOVED terminal to its existing live PTY in the target window's
/// pane. Distinct from `openTerminalInPane({ sessionId })`: this preserves the
/// moved terminal's NAME verbatim (NO renumber - it's the same terminal, just
/// in a new window). The source tab is removed WITHOUT killing
/// the PTY, so the net effect is the terminal
/// leaving the source and appearing here with the same shell + history and no
/// duplicate. The PTY lives in the shared registry, so the attach succeeds.
///
/// The tab is rebuilt from the payload's session snapshot, by the same code a
/// reload runs, so a moved terminal arrives with the state a reload of it
/// would restore and a field added to the session payload is taught to one
/// mapping rather than two that drift. A payload without a snapshot, or with
/// one this build does not read as a terminal, comes from a window on another
/// version: the shell still arrives on the wire's common fields.
///
/// Null, with nothing attached, while a close holds the close barrier over
/// the pane: the drop that brought the terminal is then not claimed, so the
/// window it came from keeps it. `byOp` is the close op the open is a step of.
export function reattachTerminalInPane(
  paneId: string,
  payload: TerminalMovePayload,
  byOp?: string,
): TerminalTab | null {
  const p = layout.nodes[paneId];
  if (!p || p.kind !== "leaf") return null;
  const sessionId = payload.terminalSessionId?.trim();
  if (!sessionId) return null;
  if (closeBarrierRefuses({ panes: [p.id] }, byOp)) return null;
  const snapshot = payload.ser?.k === "t" ? payload.ser : undefined;
  const group = payload.group?.trim();
  const tab: TerminalTab = snapshot
    ? restoreTerminalTabFromSer(snapshot)
    : {
        kind: "terminal",
        id: id("term"),
        // Preserve the last rendered value until the authoritative attach
        // prelude returns the live pair for this existing session.
        title: payload.title?.trim() || "Terminal",
        createdAt: Date.now(),
        broadcastEnabled: false,
        broadcastTargetIds: [],
        group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
      };
  // The three a session snapshot has no slot for. The live session is what
  // makes this a move rather than a fresh spawn; the environment provenance is
  // immutable and carried until the same session's attach prelude refreshes
  // it; the working directory mirrors the source so the re-attach replays from
  // where that window left off.
  if (tab.terminalSessionId !== sessionId) ensureTerminalKeyboardProtocol(tab, true);
  tab.terminalSessionId = sessionId;
  tab.terminalEnvTabName = payload.terminalEnvTabName;
  tab.cwd = payload.cwd?.trim() || undefined;
  placeMovedTerminal(p, tab, snapshot);
  return tab;
}

/// What a terminal with no session carries to another window to rebuild it:
/// its session snapshot, which holds no session, and the working directory
/// beside it. A window on an older build sends the kind and the title alone,
/// so every field is optional.
export type MovedTerminalPayload = {
  title?: string;
  group?: string;
  cwd?: string;
  ser?: SerTab;
};

/// Open a terminal moved here from another window with no session to
/// re-attach: its shell exited, or it never started. The tab is rebuilt from
/// the payload's snapshot as a reload rebuilds it and starts a new shell, so it
/// keeps nothing that belongs to a running session: no session id, no keyboard
/// protocol a session negotiated, and no controlled flag, which travels only
/// with a live session, as the start command and environment it describes do
/// not travel. This build's snapshot of a tab with no session holds none of
/// them; another build's might.
///
/// Null, with nothing opened, while a close holds the close barrier over the
/// pane: the drop that brought the terminal is then not claimed, so the
/// window it came from keeps it. `byOp` is the close op the open is a step of.
export function openMovedTerminalInPane(
  paneId: string,
  payload: MovedTerminalPayload,
  byOp?: string,
): TerminalTab | null {
  const p = layout.nodes[paneId];
  if (!p || p.kind !== "leaf") return null;
  if (closeBarrierRefuses({ panes: [p.id] }, byOp)) return null;
  const snapshot = payload.ser?.k === "t" ? payload.ser : undefined;
  const group = payload.group?.trim();
  const tab: TerminalTab = snapshot
    ? restoreTerminalTabFromSer(snapshot)
    : {
        kind: "terminal",
        id: id("term"),
        title: payload.title?.trim() || "Terminal",
        createdAt: Date.now(),
        broadcastEnabled: false,
        broadcastTargetIds: [],
        group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
      };
  tab.terminalSessionId = undefined;
  tab.keyboardProtocol = undefined;
  tab.keyboardProtocolGeneration = undefined;
  tab.controlledTerminal = undefined;
  // A session snapshot has no slot for the working directory; the payload
  // carries it beside the snapshot, as a re-attach's does.
  tab.cwd = payload.cwd?.trim() || undefined;
  placeMovedTerminal(p, tab, snapshot);
  return tab;
}

/// The status a window shows for a terminal moved here with no session: it
/// opened a new shell, and what did not move, named and never valued. `left`
/// is the payload's list; the session is named whatever it holds, since it
/// never moves.
export function movedTerminalStatus(title: string, left: unknown): string {
  const named = Array.isArray(left) ? left : [];
  const stayed = [
    "session",
    ...(named.includes("command") ? ["start command"] : []),
    ...(named.includes("environment") ? ["environment"] : []),
  ];
  const list =
    stayed.length === 1 ? stayed[0] : `${stayed.slice(0, -1).join(", ")} and ${stayed.at(-1)}`;
  return `Moved terminal ${title} opened a new shell here; its ${list} did not move`;
}

/// Put a terminal moved here from another window in its pane, active.
function placeMovedTerminal(p: LeafNode, tab: TerminalTab, snapshot: SerTab | undefined): void {
  const side = paneSide(p);
  mutablePaneTabs(p, side).push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
  layout.activePaneId = p.id;
  // Bubble visibility is per-window UI state keyed by tab id, not a tab field,
  // so it does not ride the snapshot into the rebuilt tab. A prompt still in
  // the queue is only actionable with the bubble open, which is why a reload
  // reopens it and why a move does too.
  if (snapshot?.rpv) showRichPromptForTab(tab.id);
  if (snapshot?.rpt) setRichPromptToolbarOpen(tab.id, true);
  // Pull keyboard focus to the just-dropped terminal: making it the active
  // tab isn't enough on its own (the terminal's focus effect only grabs the
  // terminal on a focus pulse), so fire the same pulse a chord-driven tab
  // switch uses.
  bumpTabFocusPulse();
}

export type OpenGraphOptions = Partial<
  Pick<GraphTab, "depth" | "expanded" | "pendingSelectId" | "title" | "filters">
> & {
  side?: PaneSide;
  focus?: boolean;
};

/// What every graph tab is titled until a node is selected.
export const GRAPH_TAB_TITLE = "path=workspace";

/// A graph tab is the one graph of the whole workspace: a tag, a mention,
/// a contact, a language, a file or a directory is a selection in it. A
/// saved tab or a link from when a tab carried a scope of its own (`dir:`,
/// `file:`, `tag:`, `mention:`, `contact:`, `language:`) therefore reads
/// as the workspace with that node selected, and a directory scope's path
/// opened. A selection the tab or link names wins over the one its scope
/// implies.
function oneGraphOf(
  scopeId: string,
  select: string | null,
  expanded: Record<string, boolean>,
): { select: string | null; expanded: Record<string, boolean> } {
  const scoped = selectionOfScope(scopeId);
  if (!scoped) return { select, expanded };
  return {
    select: select ?? scoped.select,
    expanded: scoped.dir === null ? expanded : { ...openedForPath(scoped.dir), ...expanded },
  };
}

export const DEFAULT_GRAPH_FILTERS: GraphFilters = {
  link: true,
  tag: true,
  mention: true,
  language: true,
  img: true,
  folder: true,
  markdown: true,
  source: true,
};

export function openGraphInActivePane(opts: OpenGraphOptions = {}): GraphTab {
  return openGraphInPane(layout.activePaneId, opts);
}

export function openGraphInPane(paneId: string, opts: OpenGraphOptions = {}): GraphTab {
  const p = pane(paneId);
  const side = opts.side ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  // No dedup on spawn. Each invocation creates a fresh graph tab with
  // its own selection, filters and opened directories so the user can
  // compare two views side-by-side. Callers that want "activate the
  // existing one" can find it on `pane.tabs` and set `activeTabId`.
  const tab: GraphTab = {
    kind: "graph",
    id: id("graph"),
    title: opts.title ?? GRAPH_TAB_TITLE,
    depth: opts.depth ?? 1,
    expanded: { ...opts.expanded, "": true },
    filters: opts.filters ? { ...opts.filters } : { ...DEFAULT_GRAPH_FILTERS },
    inspectorOpen: false,
    // The graph opens on a node: the one the caller names, or the
    // workspace's own (id "", the server's directory_node_id("")), so
    // focus-on-select spotlights it and the inspector opens on it through
    // the pending-selection path.
    pendingSelectId: opts.pendingSelectId ?? "",
  };
  tabs.push(tab);
  placeCreatedTab(p, side, tab.id, opts.focus);
  return tab;
}

export type OpenBrowserOptions = {
  select?: string | null;
  side?: PaneSide;
  focus?: boolean;
};

export function openBrowserInActivePane(opts: OpenBrowserOptions = {}): BrowserTab {
  return openBrowserInPane(layout.activePaneId, opts);
}

export function openBrowserInPane(
  paneId: string,
  opts: OpenBrowserOptions = {},
): BrowserTab {
  const p = pane(paneId);
  const side = opts.side ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  // No dedup. Each press spawns a new browser tab with its own current
  // dir and inspector state.
  const tab: BrowserTab = {
    kind: "browser",
    id: id("browser"),
    title: nextBrowserTitle(),
    inspectorOpen: defaultBrowserInspectorOpen(),
    ...(opts.select ? { selected: opts.select } : {}),
  };
  tabs.push(tab);
  placeCreatedTab(p, side, tab.id, opts.focus);
  return tab;
}

/// Mirrors `nextTerminalTitle`: walk every existing browser tab,
/// find the highest "Files" / "Files N" number, return next. The
/// title is what `browserTabLabel`'s fallback path uses when the
/// workspace context isn't wired (unit tests, edge surfaces) AND it
/// also matters when two unselected FB tabs sit side-by-side - /// numbering disambiguates them in the tab strip.
function nextBrowserTitle(): string {
  let max = 0;
  let hasUnnumbered = false;
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind !== "browser") continue;
      const match = /^Files(?: (\d+))?$/.exec(tab.title);
      if (!match) continue;
      if (match[1] === undefined) {
        hasUnnumbered = true;
      } else {
        const n = Number(match[1]);
        if (Number.isInteger(n) && n > max) max = n;
      }
    }
  }
  if (!hasUnnumbered) return "Files";
  return `Files ${Math.max(max + 1, 2)}`;
}

/// The narrowest window laid out as a desktop's rather than a phone's: wide
/// enough to float a tab's side cards beside its content.
const WIDE_SCREEN_MIN_PX = 768;

/// Whether this screen is not a phone's, the rule the tabs' default side
/// cards follow. True with no window.
export function wideScreen(): boolean {
  if (typeof window === "undefined") return true;
  return window.innerWidth >= WIDE_SCREEN_MIN_PX;
}

export function defaultBrowserInspectorOpen(): boolean {
  return wideScreen();
}

type TerminalMetadataSink = (metadata: TerminalMetadata) => boolean;
const terminalMetadataSinks = new Map<string, TerminalMetadataSink>();

function terminalMetadataDivergenceKey(tab: TerminalTab): string | null {
  const stale = terminalStaleEnvironmentVariables(tab);
  if (stale.length === 0) return null;
  return JSON.stringify([
    terminalTabName(tab),
    terminalTabGroup(tab),
    tab.terminalEnvTabName,
    tab.terminalEnvTabGroup,
  ]);
}

function applyTerminalLiveMetadata(
  tab: TerminalTab,
  name: string,
  group: string | null | undefined,
): TerminalMetadata {
  const settled = normalizeTerminalMetadata(name, group);
  const current = currentTerminalMetadata(tab);
  const draft = tab.terminalMetadataDraft;
  const draftIsClean =
    !tab.terminalMetadataPending &&
    !tab.terminalMetadataError &&
    (!draft || (draft.name === current.name && draft.group === current.group));
  const changed = current.name !== settled.name || current.group !== settled.group;
  tab.title = settled.name;
  setTerminalGroup(tab, settled.group);
  if (draftIsClean) tab.terminalMetadataDraft = settled;
  if (changed) {
    tab.terminalEnvNamePromptDismissed = false;
    tab.terminalEnvPromptDismissedFor = undefined;
    paneModeMarkStaleForAuthoritativeMetadata(tab);
  }
  return settled;
}

export function registerTerminalMetadataSink(
  sessionId: string,
  sink: TerminalMetadataSink,
): () => void {
  terminalMetadataSinks.set(sessionId, sink);
  return () => {
    if (terminalMetadataSinks.get(sessionId) !== sink) return;
    terminalMetadataSinks.delete(sessionId);
    failTerminalMetadataRename(
      sessionId,
      "Connection closed before the metadata update was confirmed.",
    );
  };
}

/// Submit one atomic name/group proposal through the mounted terminal socket.
/// The tab and roster stay authoritative until a `renamed` frame settles it.
export function proposeTerminalMetadata(
  tab: TerminalTab,
  name: string,
  group: string | null | undefined,
): boolean {
  if (tab.terminalMetadataPending) return false;
  const proposal = normalizeTerminalMetadata(name, group);
  tab.terminalMetadataDraft = { name, group: group ?? "" };
  tab.terminalMetadataError = undefined;

  const sessionId = tab.terminalSessionId;
  const sink = sessionId ? terminalMetadataSinks.get(sessionId) : undefined;
  if (!sessionId || !sink) {
    tab.terminalMetadataError = "Terminal is disconnected.";
    return false;
  }

  tab.terminalMetadataPending = proposal;
  let sent = false;
  try {
    sent = sink(proposal);
  } catch {
    sent = false;
  }
  if (!sent) {
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = "Terminal is disconnected.";
    return false;
  }
  return true;
}

export function renameTerminalTab(
  tab: TerminalTab,
  title: string,
  group = terminalMetadataDraft(tab).group,
): boolean {
  return proposeTerminalMetadata(tab, title, group);
}

/// Apply a successful `renamed` acknowledgement to every local copy of the
/// terminal session. The server's complete settled pair replaces the draft.
export function resolveTerminalMetadataRename(
  sessionId: string,
  name: string,
  group: string | null | undefined,
): void {
  const settled = normalizeTerminalMetadata(name, group);
  for (const tab of terminalTabsBySession(sessionId)) {
    applyTerminalLiveMetadata(tab, settled.name, settled.group);
    tab.terminalMetadataDraft = settled;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = undefined;
  }
}

/// Resolve a nonfatal `rename_failed` frame. The authoritative pair remains
/// unchanged and the submitted draft stays available for correction.
export function failTerminalMetadataRename(sessionId: string, message: string): void {
  for (const tab of terminalTabsBySession(sessionId)) {
    if (!tab.terminalMetadataPending) continue;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = message.trim() || "Terminal metadata update failed.";
  }
}

/// Apply the authoritative attach prelude. A reconnect cancels any unconfirmed
/// proposal and never resubmits it; the server snapshot wins in full.
export function applyTerminalSessionMetadata(
  tab: TerminalTab,
  metadata: TerminalSessionMetadata,
): void {
  const previousDivergence = terminalMetadataDivergenceKey(tab);
  const live = applyTerminalLiveMetadata(tab, metadata.name, metadata.group);
  tab.terminalEnvTabName = metadata.spawnName ?? undefined;
  tab.terminalEnvTabGroup = metadata.spawnGroup ?? undefined;
  tab.terminalMetadataDraft = live;
  tab.terminalMetadataPending = undefined;
  tab.terminalMetadataError = undefined;
  if (previousDivergence !== terminalMetadataDivergenceKey(tab)) {
    tab.terminalEnvNamePromptDismissed = false;
    tab.terminalEnvPromptDismissedFor = undefined;
  }
}

export type TerminalEnvironmentVariable = "$CHAN_TAB_NAME" | "$CHAN_TAB_GROUP";

export function terminalStaleEnvironmentVariables(
  tab: TerminalTab,
): TerminalEnvironmentVariable[] {
  if (!tab.terminalSessionId) return [];
  const stale: TerminalEnvironmentVariable[] = [];
  if (
    tab.terminalEnvTabName != null &&
    terminalTabName(tab) !== tab.terminalEnvTabName
  ) {
    stale.push("$CHAN_TAB_NAME");
  }
  if (
    tab.terminalEnvTabGroup != null &&
    terminalTabGroup(tab) !== (tab.terminalEnvTabGroup.trim() || DEFAULT_TERMINAL_GROUP)
  ) {
    stale.push("$CHAN_TAB_GROUP");
  }
  return stale;
}

export function terminalEnvTabNameStale(tab: TerminalTab): boolean {
  return terminalStaleEnvironmentVariables(tab).includes("$CHAN_TAB_NAME");
}

export function terminalEnvironmentPromptDismissed(tab: TerminalTab): boolean {
  const key = terminalMetadataDivergenceKey(tab);
  return key !== null && tab.terminalEnvPromptDismissedFor === key;
}

export function dismissTerminalEnvironmentPrompt(tab: TerminalTab): void {
  const key = terminalMetadataDivergenceKey(tab);
  if (!key) return;
  tab.terminalEnvPromptDismissedFor = key;
  tab.terminalEnvNamePromptDismissed = true;
}

export function markTerminalEnvironmentRestarted(tab: TerminalTab): void {
  tab.terminalEnvTabName = terminalTabName(tab);
  tab.terminalEnvTabGroup = terminalTabGroup(tab);
  tab.terminalEnvNamePromptDismissed = false;
  tab.terminalEnvPromptDismissedFor = undefined;
}

export function setTerminalBroadcastEnabled(tab: TerminalTab, enabled: boolean): void {
  const members = terminalBroadcastGroupIds();
  if (enabled) {
    members.add(tab.id);
  } else {
    members.delete(tab.id);
  }
  applyTerminalBroadcastMembers(members);
}

export function setTerminalBroadcastTarget(
  tab: TerminalTab,
  targetId: string,
  enabled: boolean,
): void {
  void tab;
  const next = terminalBroadcastGroupIds();
  if (enabled) next.add(targetId);
  else next.delete(targetId);
  applyTerminalBroadcastMembers(next);
}

export function terminalBroadcastMemberIds(tab: TerminalTab): string[] {
  // Broadcast is scoped to the source's group: only same-group terminals
  // are ever members. A single-member group has no targets (no-op).
  const group = terminalTabGroup(tab);
  const inGroup = new Set(
    allTerminalTabs()
      .filter((t) => terminalTabGroup(t) === group)
      .map((t) => t.id),
  );
  return [...terminalBroadcastGroupIds()].filter((id) => inGroup.has(id));
}

export function removeTerminalFromBroadcastGroup(tab: TerminalTab, memberId: string): void {
  void tab;
  const next = terminalBroadcastGroupIds();
  next.delete(memberId);
  applyTerminalBroadcastMembers(next);
}

function terminalBroadcastGroupIds(): Set<string> {
  const validIds = new Set(allTerminalTabs().map((tab) => tab.id));
  const ids = new Set<string>();
  for (const tab of allTerminalTabs()) {
    if (tab.broadcastEnabled) ids.add(tab.id);
    for (const targetId of tab.broadcastTargetIds) ids.add(targetId);
  }
  return new Set([...ids].filter((id) => validIds.has(id)));
}

function applyTerminalBroadcastMembers(members: Set<string>): void {
  const next = new Set(members);
  for (const tab of allTerminalTabs()) {
    if (!next.has(tab.id)) {
      tab.broadcastEnabled = false;
      tab.broadcastTargetIds = [];
      continue;
    }
    tab.broadcastEnabled = true;
    tab.broadcastTargetIds = [...next].filter((id) => id !== tab.id);
  }
}

// --- Cross-window terminal roster ---
// `allTerminalTabs()` is this window's local layout only. The roster carries
// every live session across ALL windows of the tenant (all standalone
// terminal windows, or all windows of one workspace), so a window can see
// same-group terminals it does not host. Seeded from `api.terminalRoster()`
// on `/ws` (re)connect and refreshed by `terminal_roster` `/ws` frames.
let terminalRoster = $state<TerminalRosterEntry[]>([]);

/// Replace the roster wholesale (the server pushes full snapshots, so there
/// is no delta to reconcile). Called by the `/ws` `terminal_roster` handler
/// and the reconnect seed.
export function applyTerminalRoster(entries: TerminalRosterEntry[]): void {
  terminalRoster = entries;
  reconcileLocalMetadataFromRoster(entries);
}

/// Align every local copy with the server's atomic live name/group pair. A
/// component draft remains separate, so a roster update cannot be overwritten
/// merely by repainting the controls.
function reconcileLocalMetadataFromRoster(entries: TerminalRosterEntry[]): void {
  for (const entry of entries) {
    for (const tab of terminalTabsBySession(entry.id)) {
      applyTerminalLiveMetadata(
        tab,
        entry.tab_name ?? terminalTabName(tab),
        entry.tab_group,
      );
    }
  }
}

/// Same-group sessions in OTHER windows of this tenant that a page holds. The
/// broadcast menu lists these under other windows, the `Group broadcast`
/// toggle and its check count them, and the indicator counts the ones that
/// have opted in. Sessions with no `window_id` are skipped: they cannot be
/// attributed to a window, and this window's own sessions are excluded
/// (already shown as local tabs). So is a session whose window no page holds
/// (`window_live` false): only its window's page flips its broadcast flag, so
/// a toggle routed there changes nothing, and a group toggle that waited for
/// it to join could never clear the group. It rejoins with its own flag once
/// a page holds its window again. A roster without `window_live` comes from
/// an older server and reads every member as live.
export function crossWindowBroadcastMembers(tab: TerminalTab): TerminalRosterEntry[] {
  const group = terminalTabGroup(tab);
  const myWindow = sessionWindowId();
  return terminalRoster.filter(
    (e) =>
      e.tab_group === group &&
      e.window_id != null &&
      e.window_id !== myWindow &&
      e.window_live !== false,
  );
}

/// How many OTHER terminals this terminal's broadcast input reaches: local
/// same-window targets plus same-group cross-window members that have opted
/// in (broadcast on). Mirrors the server's cross-window fan gate, which only
/// delivers to members with their own broadcast toggle on, over the live
/// group: a member whose window no page holds is not counted, though the
/// server still fans input to it while its own toggle is on. Drives the
/// broadcast indicator's count.
export function terminalBroadcastReachCount(tab: TerminalTab): number {
  // Input fans out to the source's group only (terminalBroadcastMemberIds),
  // while the targets are the window-wide union.
  const inGroup = new Set(terminalBroadcastMemberIds(tab));
  const local = tab.broadcastTargetIds.filter((id) => inGroup.has(id)).length;
  const cross = crossWindowBroadcastMembers(tab).filter((e) => e.broadcast).length;
  return local + cross;
}

/// One terminal a terminal's broadcast list offers: the terminal itself, a
/// terminal of its group in this window, or a member of the group in another
/// window that a page holds.
export type TerminalBroadcastTarget = {
  /// The tab id of a terminal in this window, the session id of a member in
  /// another.
  id: string;
  name: string;
  /// The terminal itself, whose entry turns its own broadcast on or off.
  self: boolean;
  /// A member in another window, which flips through the server.
  otherWindow: boolean;
  on: boolean;
  /// Turn the target on or off. For a member in another window the promise
  /// settles when the server has taken the request; the roster then carries
  /// the member's new state.
  set: (on: boolean) => void | Promise<void>;
};

/// A terminal's broadcast list in the order it is shown: the terminal
/// itself, the other terminals of its group in this window, then the group's
/// members in other windows. The terminal's menu and the launcher's choice
/// both list these, so they offer the same terminals with the same state.
export function terminalBroadcastTargets(tab: TerminalTab): TerminalBroadcastTarget[] {
  const group = terminalTabGroup(tab);
  const selected = new Set(terminalBroadcastMemberIds(tab));
  const local = allTerminalTabs()
    .filter((t) => terminalTabGroup(t) === group)
    .sort((a, b) => {
      if (a.id === tab.id) return -1;
      if (b.id === tab.id) return 1;
      return 0;
    })
    .map((target): TerminalBroadcastTarget => {
      const self = target.id === tab.id;
      return {
        id: target.id,
        name: terminalTabName(target),
        self,
        otherWindow: false,
        on: self ? tab.broadcastEnabled : selected.has(target.id),
        set: (on) =>
          self
            ? setTerminalBroadcastEnabled(tab, on)
            : setTerminalBroadcastTarget(tab, target.id, on),
      };
    });
  const cross = crossWindowBroadcastMembers(tab).map(
    (member): TerminalBroadcastTarget => ({
      id: member.id,
      name: member.tab_name ?? "terminal",
      self: false,
      otherWindow: true,
      on: member.broadcast,
      set: (on) => api.setTerminalSessionBroadcast(member.id, on),
    }),
  );
  return [...local, ...cross];
}

export function setTerminalSession(tab: TerminalTab, sessionId: string): void {
  exitedTerminalIdentities.delete(tab);
  const wasFresh = !tab.terminalSessionId || tab.terminalSessionId !== sessionId;
  if (tab.terminalSessionId !== sessionId) ensureTerminalKeyboardProtocol(tab, true);
  tab.terminalSessionId = sessionId;
  // The session prelude is authoritative even when this was a known-session
  // reattach. Drop one-shot spawn data promptly; env values may be sensitive.
  tab.spawnCommand = undefined;
  tab.spawnEnv = undefined;
  if (wasFresh) {
    tab.submitAgent = undefined;
    tab.terminalEnvTabName = undefined;
    tab.terminalEnvTabGroup = undefined;
    tab.terminalEnvNamePromptDismissed = false;
    tab.terminalEnvPromptDismissedFor = undefined;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = undefined;
  }
}

export function setTerminalSubmitAgent(
  tab: TerminalTab,
  submitAgent: SubmitAgent | undefined,
): void {
  tab.submitAgent = submitAgent;
}

export function setTerminalActivity(tab: TerminalTab, active: boolean): void {
  tab.terminalActivity = active || undefined;
  // Seeing the terminal (active=false) clears the pulse too: the dot is
  // gone entirely, not left mid-pulse.
  if (!active) tab.terminalActivityPulsing = undefined;
}

/// Drive the unseen-output dot's pulse. True while output is actively
/// arriving; false once it stops (the dot goes solid while unseen).
export function setTerminalActivityPulsing(tab: TerminalTab, pulsing: boolean): void {
  tab.terminalActivityPulsing = pulsing || undefined;
}

/// MESSAGE depth of this terminal's server-side write queue. 0 collapses to
/// undefined so badges/labels render on truthiness like terminalActivity.
export function setTerminalQueueDepth(tab: TerminalTab, depth: number): void {
  tab.queueDepth = depth > 0 ? depth : undefined;
}

export function setTerminalProgramStatus(tab: TerminalTab, status: ProgramStatus): void {
  tab.programStatus = status;
}

/// Replace what the terminal is known to run; undefined when the server sent
/// no reading.
export function setTerminalProgram(tab: TerminalTab, program: TerminalProgram | undefined): void {
  tab.terminalProgram = program;
}

/// Set a terminal's own secret-masking choice as the tab starts its
/// terminal, and drop the mark an earlier masker left when it failed: each
/// start builds a new terminal with its own masker, and a failure is the
/// masker's that had it.
export function seedTerminalSecretMasking(tab: TerminalTab, enabled: boolean): void {
  tab.secretMasking = enabled;
  tab.secretMaskingFailed = undefined;
}

/// Record that a terminal's masker stopped working. Its own choice goes off
/// with it, so the toggle reads what the screen shows.
export function failTerminalSecretMasking(tab: TerminalTab): void {
  tab.secretMasking = false;
  tab.secretMaskingFailed = true;
}

/// Whether Privacy mode masks secrets in every terminal, over each one's own
/// choice.
function privacyMasksTerminalSecrets(): boolean {
  return privacy.enabled && privacy.mask_terminal_secrets;
}

/// Whether secret masking is in effect on a terminal: by its own choice or by
/// Privacy mode, and by neither once its masker has failed.
export function terminalSecretMaskingOn(tab: TerminalTab): boolean {
  return !tab.secretMaskingFailed && (tab.secretMasking === true || privacyMasksTerminalSecrets());
}

/// Flip a terminal's own secret-masking choice and say so on the status
/// line. Privacy mode holds masking on, so under it the choice stays as it is
/// and the status says why; a masker that failed is tried again. Returns
/// whether the choice changed.
export function toggleTerminalSecretMasking(tab: TerminalTab): boolean {
  if (privacyMasksTerminalSecrets() && !tab.secretMaskingFailed) {
    notify("Secret masking is enabled by Privacy mode");
    return false;
  }
  tab.secretMaskingFailed = false;
  tab.secretMasking = !tab.secretMasking;
  notify(`Secret masking ${tab.secretMasking ? "enabled" : "disabled"} for this terminal`);
  return true;
}

/// The server's tmux consent state for the attached page, applied for the
/// `session` frame of each attachment and for a later snapshot with a
/// greater revision.
export function setTerminalTmuxConsent(tab: TerminalTab, consent: TmuxConsent, attach = false): void {
  if (attach || !tab.tmuxConsent || consent.revision > tab.tmuxConsent.revision) tab.tmuxConsent = consent;
}

/// Record whether the attached session shows a tmux pane; each `session`
/// frame says, so a fresh shell in the same tab clears it.
export function setTerminalTmuxPane(tab: TerminalTab, pane: TmuxPaneRef | null): void {
  tab.tmuxPane = pane ?? undefined;
}

/// Record the grid a tmux pane's host box can show, as its renderer measured
/// it; the window grid asked of tmux folds these over the layout.
export function setTerminalTmuxHostGrid(
  tab: TerminalTab,
  grid: { cols: number; rows: number } | null,
): void {
  const current = tab.tmuxHostGrid;
  if (!grid) {
    if (current) tab.tmuxHostGrid = undefined;
    return;
  }
  if (current && current.cols === grid.cols && current.rows === grid.rows) return;
  tab.tmuxHostGrid = { cols: grid.cols, rows: grid.rows };
}

/// The terminal tabs of this window that show tmux panes.
export function tmuxPaneTabs(): TerminalTab[] {
  return allTerminalTabs().filter((tab) => tab.tmuxPane && tab.terminalSessionId);
}

/// Whether this window's panes have A and B sides. A tmux window's do not:
/// each pane shows one tmux pane, and tmux has nothing to put on a second
/// side.
export function panesHaveSides(): boolean {
  return tmuxPaneTabs().length === 0;
}

/// The terminal tab a tmux request of this window rides: the active tab when
/// it shows a tmux pane (so a window mixing tmux and plain tabs still asks
/// tmux), else the first pane tab. Null when the window shows no tmux pane,
/// and nothing is to be asked: a control window asks nothing of tmux, since
/// the launcher's card for the connection is its console.
export function tmuxRequestCarrier(): TerminalTab | null {
  const active = activeTabInPane(activePane());
  if (active?.kind === "terminal" && active.tmuxPane && active.terminalSessionId) return active;
  return tmuxPaneTabs()[0] ?? null;
}

/// Whether a fresh terminal still waits for the server's next name before it
/// dials. The terminal clears it before the fetch, so a reconnect during the
/// fetch does not fetch again.
export function setTerminalPendingGlobalName(tab: TerminalTab, pending: boolean): void {
  tab.pendingGlobalName = pending;
}

/// Drop a terminal's seed when its send is scheduled, before the delayed write
/// types it. Every connect that starts a fresh session types the seed the tab
/// still holds, so a later fresh session in the same tab would type it again.
export function clearTerminalSeedInput(tab: TerminalTab): void {
  tab.seedInput = undefined;
}

/// Start tracking an in-flight Rich Prompt message: phase "sent" (the
/// `prompt` frame went out on an open socket; no ack yet).
export function beginPendingPrompt(tab: TerminalTab, id: string): void {
  tab.pendingPrompt = { id, phase: "sent" };
}

/// Keep the message and its text until cancellation answers. The empty
/// composer must remain empty while the server still owns the queued text.
export function beginPromptRecall(tab: TerminalTab, id: string, text: string): void {
  tab.pendingPrompt = { id, phase: "recalling", recallText: text };
}

/// Resolve the in-flight prompt by id. Stale/foreign ids no-op: every
/// attached socket sees every `prompt-delivered`, so a second window (or a
/// reattach replay) must not flip a pending message it does not own.
export function resolvePendingPrompt(
  tab: TerminalTab,
  id: string,
  phase: "queued" | "delivered" | "rejected",
  depth?: number,
): void {
  const pending = tab.pendingPrompt;
  if (!pending || pending.id !== id) return;
  // A refusal proves this message was never queued and returns its text.
  // Queue and delivery frames leave the cancellation outcome to its ack.
  if (pending.phase === "recalling" && phase !== "rejected") return;
  tab.pendingPrompt = { ...pending, phase, ...(depth !== undefined ? { depth } : {}) };
}

/// Resolve a `prompt-cancelled` ack (the recall round-trip). `removed:true`
/// means the still-queued message was pulled from the queue before it hit the
/// PTY → phase "recalled" (the bubble unlocks + keeps the draft text so the
/// user edits and resubmits with a fresh id, no double-delivery). `removed:
/// false` means it raced a drain and already delivered → phase "drained" (the
/// bubble surfaces "already sent" rather than letting the user silently
/// re-edit a delivered message). Stale/foreign ids no-op (same guard as
/// `resolvePendingPrompt` -- every attached socket sees acks it doesn't own).
///
/// The ack moves a prompt that is still in flight and no other. A terminal
/// phase stands on the tab until the bubble consumes it, which it does only
/// once its draft is loaded, so the ack can arrive over one: over a refusal
/// it would read "already sent" and clear a text that was never queued.
export function resolvePromptCancelled(tab: TerminalTab, id: string, removed: boolean): void {
  const pending = tab.pendingPrompt;
  if (!pending || pending.id !== id) return;
  if (pending.phase !== "sent" && pending.phase !== "queued" && pending.phase !== "recalling") return;
  tab.pendingPrompt = { ...pending, phase: removed ? "recalled" : "drained" };
}

/// On (re)attach, re-prove a RESTORED pending Rich Prompt message against the
/// server's authoritative `queued_prompt_ids` (FIFO order) so a queued message
/// survives a window reload (GAP 2 / the reload contract). If the restored id
/// is still in the queue, re-lock + re-show it with its position (index + 1);
/// if it's gone (drained/delivered before the reload) clear it so the editor
/// unlocks. Only acts on a restored in-flight phase ("queued"/"sent"); a
/// terminal phase is left for the bubble's own resolution. Mutates outside any
/// `$derived` (caller is the WS `session`-frame handler).
export function reproveRestoredPrompt(tab: TerminalTab, queuedIds: string[]): void {
  const pending = tab.pendingPrompt;
  if (!pending) return;
  // Only re-prove a "queued" message (the persisted/acked state). A live "sent"
  // (just submitted, pre-ack) is the ack flow's to resolve -- a reattach session
  // frame must not race-clear it before its prompt-ack arrives.
  if (pending.phase !== "queued") return;
  const idx = queuedIds.indexOf(pending.id);
  if (idx >= 0) {
    tab.pendingPrompt = { ...pending, phase: "queued", depth: idx + 1 };
  } else {
    tab.pendingPrompt = undefined;
  }
}

/// Fail the in-flight prompt unconditionally (WS close / session end / ack
/// timeout -- paths with no message id in hand). The bubble unlocks, keeps
/// the text, and labels honestly: the message may still be queued
/// server-side, but this client can no longer observe its delivery.
export function failPendingPrompt(tab: TerminalTab): void {
  const pending = tab.pendingPrompt;
  if (!pending) return;
  tab.pendingPrompt = { ...pending, phase: "failed" };
}

/// Stop tracking the prompt: the composer consumed its final phase, or the
/// user took the text back to edit it.
export function clearPendingPrompt(tab: TerminalTab): void {
  tab.pendingPrompt = undefined;
}

export function clearTerminalSession(tab: TerminalTab, retainProgramStatus = false): void {
  const [session, generation] = terminalCloseIdentity(tab);
  if (tab.terminalMetadataPending) {
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError =
      "Connection closed before the metadata update was confirmed.";
  }
  tab.terminalSessionId = undefined;
  ensureTerminalKeyboardProtocol(tab, true);
  if (retainProgramStatus && session && (generation === undefined || isTerminalKeyboardProtocolGeneration(generation))) {
    exitedTerminalIdentities.set(tab, [session, generation]);
  }
  tab.cliCommandPending = undefined;
  if (!retainProgramStatus) tab.programStatus = undefined;
  // Unlike the final status, the reading never outlives the session: nothing
  // runs in an ended one.
  tab.terminalProgram = undefined;
  tab.tmuxConsent = undefined;
  tab.tmuxPane = undefined;
  tab.submitAgent = undefined;
  tab.terminalActivity = undefined;
  tab.terminalActivityPulsing = undefined;
  tab.terminalEnvTabName = undefined;
  tab.terminalEnvTabGroup = undefined;
  tab.terminalEnvNamePromptDismissed = false;
  tab.terminalEnvPromptDismissedFor = undefined;
}

export function allTerminalTabs(): TerminalTab[] {
  return terminalTabsIn(layout);
}

function terminalTabsBySession(sessionId: string): TerminalTab[] {
  if (!sessionId) return [];
  return allTerminalTabs().filter((tab) => tab.terminalSessionId === sessionId);
}

/// True when this window holds at least one tab of any kind. A window with no
/// tabs is a single empty leaf (the `serializeLayout` null case) or an all-empty
/// split; both serialize to nothing worth recording. The desktop red-dot close
/// uses this to close an empty window straight away (never recording it) versus
/// prompting Hide / Close / Cancel for a window with real tabs.
export function hasAnyTab(): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && paneHasAnyTabs(node),
  );
}

export function hasGraphTab(): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.kind === "graph"),
  );
}

export function hasBrowserTab(): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.kind === "browser"),
  );
}

/// `interrupt` marks input from an interrupt key press, which does not wait
/// behind a terminal's held input.
type TerminalInputSink = (data: string, binary?: boolean, interrupt?: boolean) => void;
const terminalInputSinks = new Map<string, TerminalInputSink>();
type TerminalCloseSink = () => boolean | void | Promise<boolean | void>;
const terminalCloseSinks = new Map<string, TerminalCloseSink>();

/// Tab ids that are LEAVING this window via a session-preserving cross-window
/// move. When `closeTab` tears such a tab down, the terminal close-sink
/// (`closeTerminalForTab` in TerminalTab.svelte) consults this set and SKIPS
/// the WS `close` frame, so the PTY stays alive in the shared `/terminal`
/// registry for the target window to re-attach to. The Rich Prompt draft stays
/// too, since the moved tab names it in its new window; the bubble's entries
/// are window-local and go - the tab really is gone from THIS window. A tab
/// with no session is marked as well, for its draft. The set carries this
/// state because the close-sink takes no args; it is drained on consult (see
/// `isTerminalMoving`) so a normal later close of a re-created tab with a
/// colliding id still kills its PTY.
const terminalsMovingOut = new Set<string>();

/// Mark a terminal tab as moving to another window (its PTY, if it has one,
/// and its Rich Prompt draft kept) for the duration of the drag-end close.
/// Called by the source pane's drag-end before `closeTab`.
export function markTerminalMovingOut(tabId: string): void {
  terminalsMovingOut.add(tabId);
}

/// Whether `tabId` is leaving via a move to another window; consumes the flag
/// (one-shot) so it can't leak into a later real close. The terminal
/// close-sink calls this to decide whether to send the WS `close` frame and
/// discard the Rich Prompt draft.
export function isTerminalMoving(tabId: string): boolean {
  return terminalsMovingOut.delete(tabId);
}

/// A terminal a cross-window MOVE carried away: `session` is its session id,
/// or null when the tab had none, having moved before its session frame gave
/// it one or after its shell exited.
export type MovedOutTerminal = { session: string | null };

/// What the most recent tab close carried away: a moved terminal, or null for a
/// real close or a non-terminal tab. `closeTab` sets it just before it removes
/// the tab -- so the empty-window discard guard, which fires reactively right
/// after, reads the LAST close's intent deterministically (set before the
/// mutation, no effect-vs-teardown ordering race). A non-move close clears it.
let lastMovedOut: MovedOutTerminal | null = null;

/// One-shot read for the window-discard guard: the terminal the close that just
/// emptied this window moved out, if any. The source's discard then DELETEs its
/// blob as a move-out naming that session, so the server spares it -- the moved
/// PTY lives on, re-bound to the target window -- and reaps anything else still
/// bound here. A move-out with no session id spares the whole window.
///
/// A window that outlives its terminals (one holding a browser or an editor
/// after its last shell moved away) does not need this flag to stay set: the
/// server's reap is window-scoped (`close_for_window` matches a session's
/// CURRENT window id) and the target's attach re-binds the moved session long
/// before the user closes the remaining tab. The flag exists for the race the
/// move itself opens, where the source's DELETE can beat that attach.
export function consumeLastMovedOutSession(): MovedOutTerminal | null {
  const v = lastMovedOut;
  lastMovedOut = null;
  return v;
}

/// A close question must keep the moved session protected if it is cancelled.
export function peekLastMovedOutSession(): MovedOutTerminal | null {
  return lastMovedOut;
}

export function registerTerminalInputSink(tabId: string, sink: TerminalInputSink): () => void {
  terminalInputSinks.set(tabId, sink);
  return () => {
    if (terminalInputSinks.get(tabId) === sink) terminalInputSinks.delete(tabId);
  };
}

// Rich Prompt sender. Mirrors the input-sink registry but feeds the terminal
// WS `prompt` frame (NOT the raw `input` keystroke path): each TerminalTab
// registers a sink that enqueues into THIS session's server-side write queue,
// where it shares one FIFO with `cs terminal write` and auto-submits in order.
// Keeping it a separate registry lets the Rich Prompt bubble reach the active
// terminal without touching TerminalTab internals. The sink returns whether the
// frame actually went out (the WS was open) so callers can retry a freshly-
// spawned terminal whose socket has not connected yet (the team lead bootstrap).
type TerminalPromptSink = (data: string, agent?: string, id?: string) => boolean;
const terminalPromptSinks = new Map<string, TerminalPromptSink>();

export function registerTerminalPromptSink(
  tabId: string,
  sink: TerminalPromptSink,
): () => void {
  terminalPromptSinks.set(tabId, sink);
  return () => {
    if (terminalPromptSinks.get(tabId) === sink) terminalPromptSinks.delete(tabId);
  };
}

/// Send a prompt to a SPECIFIC terminal's write queue via its WS `prompt`
/// frame. Returns false when that terminal has no live prompt sink OR its WS
/// is not open yet (so the caller can retry). The team orchestrator uses this
/// to auto-deliver the lead's identity prompt to the freshly-spawned lead
/// terminal once its socket connects. The lead is a normal terminal, so its
/// identity arrives through the same queue as every prompt.
/// `id` tags the message for queue-visibility tracking (prompt-ack /
/// prompt-delivered frames). Omitted = fire-and-forget -- the team
/// orchestrator's lead-identity prompt stays untagged on purpose.
export function sendPromptToTerminal(
  tabId: string,
  data: string,
  agent?: string,
  id?: string,
): boolean {
  const sink = terminalPromptSinks.get(tabId);
  if (!sink) return false;
  return sink(data, agent, id);
}

/// Cancel/recall sink: send a `cancel-prompt` frame on a SPECIFIC terminal's
/// WS so the server removes a still-queued message by its `prompt_id`. Mirrors
/// the prompt sink so RichPrompt can reach the terminal's socket without owning
/// it. Returns false when the terminal has no live sink / its WS is closed.
type TerminalCancelSink = (id: string) => boolean;
const terminalCancelSinks = new Map<string, TerminalCancelSink>();

export function registerTerminalCancelSink(
  tabId: string,
  sink: TerminalCancelSink,
): () => void {
  terminalCancelSinks.set(tabId, sink);
  return () => {
    if (terminalCancelSinks.get(tabId) === sink) terminalCancelSinks.delete(tabId);
  };
}

export function sendCancelToTerminal(tabId: string, id: string): boolean {
  const sink = terminalCancelSinks.get(tabId);
  if (!sink) return false;
  return sink(id);
}

/// A mounted editor body's buffered input.
export type PendingEditFlush = {
  /// Commits the input, and sends what a live session or a board would
  /// send for it, before a close, a move or a reload inspects the tab.
  send(): void;
  /// Commits the input with nothing sent, for a recovery copy written while
  /// the page hides; true when some input stayed unread.
  hold(): boolean;
  /// Checks for unread input without committing or sending it.
  pending?(): boolean;
};

/// The members of each tab id, one per mounted editor body, in the order they registered. A tab can have two bodies mounted at once (a move's old body still up beside the new one), and each holds input of its own, so every check and drain below reads them all.
const pendingEditFlushes = new Map<string, Set<PendingEditFlush>>();

function editFlushMembers(tabId: string): PendingEditFlush[] {
  return [...(pendingEditFlushes.get(tabId) ?? [])];
}

/// Registers one mounted body's flush as a member of `tabId`; the returned function removes that member alone, and the others stay.
export function registerPendingEditFlush(tabId: string, flush: PendingEditFlush): () => void {
  let members = pendingEditFlushes.get(tabId);
  if (members === undefined) pendingEditFlushes.set(tabId, (members = new Set()));
  members.add(flush);
  return () => {
    const now = pendingEditFlushes.get(tabId);
    if (now === undefined || !now.delete(flush)) return;
    if (now.size === 0) pendingEditFlushes.delete(tabId);
  };
}

/// Runs the hold of every member of `tabId`: true when any of them kept input it could not read, or its hold threw, which is logged, since what a failed hold read is not known. Every member holds, whatever an earlier one answered. A tab with no mounted editor holds nothing: false.
export function holdTabEdits(tabId: string): boolean {
  let unread = false;
  for (const flush of editFlushMembers(tabId)) {
    try {
      if (flush.hold()) unread = true;
    } catch (err) {
      console.error("[chan] holding an editor's input failed", err);
      unread = true;
    }
  }
  return unread;
}

/// Whether any member of `tabId` has input pending or refused while frozen. A frozen editor cannot take input into its tab; one that cannot tell whether input is pending counts as pending, so the close leaves the tab open.
export function tabInputPending(tabId: string): boolean {
  return editFlushMembers(tabId).some((flush) => {
    try {
      return flush.pending?.() === true;
    } catch (err) {
      console.error("[chan] checking an editor's input failed", err);
      return true;
    }
  });
}

/// Whether input of `tabId` may still be outside its text, read without draining: a view of its hub that composes, holds unread input or lags (`busy`), or a member with input pending or refused while frozen. A close or a copy that takes the tab's text asks this last.
export function tabInputAtRisk(tabId: string): boolean {
  return hubFor(tabId)?.busy() === true || tabInputPending(tabId);
}

/// Runs the send of every member of `tabId`. A throw reaches the caller once every member has sent, so one body's failure does not leave another's input unsent.
export function sendTabEdits(tabId: string): void {
  let failure: { err: unknown } | null = null;
  for (const flush of editFlushMembers(tabId)) {
    try {
      flush.send();
    } catch (err) {
      failure ??= { err };
    }
  }
  if (failure !== null) throw failure.err;
}

/// The tabs with a registered member: those with a mounted editor.
export function editFlushTabIds(): string[] {
  return [...pendingEditFlushes.keys()];
}

/// Commit the buffered input of each of `tabs` that has a mounted editor,
/// for a caller about to read their buffers. A commit that throws is not
/// caught: it stops the caller before the caller reads a buffer that lacks
/// the input, so a scripted pane close answers with the error and a move
/// copies nothing, where a caught throw would let either go on without it.
/// Not called from an effect or a derived, since a commit writes its tab's
/// buffer.
export function flushTabEdits(tabs: readonly Tab[]): void {
  for (const tab of tabs) if (tab.kind === "file") sendTabEdits(tab.id);
}

/// Put every tab's unsaved input in its recovery copy now, for a window
/// that may go without closing its tabs: a hide or a close of the window runs
/// none of a tab's closes, and an unload runs no component teardown and may
/// not come at all when a desktop webview is destroyed. Each mounted editor
/// holds its buffered input (`holdTabEdits`: read, nothing sent), svelte's
/// pending updates run, and every copy a tab needs is stored and proved
/// (`recoveryCopies.svelte.ts`). It never throws: its callers are an unload
/// handler and a window's hide or close, all of which must finish. Not
/// called from an effect or a derived: it runs svelte's flush.
export function flushEditsToRecovery(): void {
  storeEditsForRecovery();
}

/// `flushEditsToRecovery`, then each tab's last push before a deliberate
/// leave (a window's close or hide, a reload): the copies are kept before
/// anything is sent, so a send that throws loses nothing.
export function flushEditsBeforeLeave(): void {
  leaveWithEditsKept();
}

export function registerTerminalCloseSink(tabId: string, sink: TerminalCloseSink): () => void {
  terminalCloseSinks.set(tabId, sink);
  return () => {
    if (terminalCloseSinks.get(tabId) === sink) terminalCloseSinks.delete(tabId);
  };
}

async function runTerminalCloseSink(tab: TerminalTab): Promise<boolean> {
  const sink = terminalCloseSinks.get(tab.id);
  if (sink) {
    const result = await sink();
    return result !== false;
  }
  // No sink means the component that owns this terminal's socket is not
  // mounted, which a render boundary catching a throw from that tab is
  // enough to cause. The WS `close` frame rides that socket, so the route
  // is the only way left to tell the server, and answering true without it
  // would leave a session with no tab referencing it. A session-preserving
  // move is the one close that must keep the PTY alive.
  // Consult the move marker first, whatever the tab carries: it is a one-shot
  // that `isTerminalMoving` drains, and leaving it behind would make a later
  // close of a re-created tab with the same id skip the kill it needs.
  const moving = isTerminalMoving(tab.id);
  if (tab.terminalSessionId && !moving) {
    try {
      await api.closeTerminal(tab.terminalSessionId);
    } catch {
      // Best effort: the tab goes either way, and a session whose window is
      // gone is reaped by the roster.
    }
  }
  return true;
}

async function runTerminalCloseSinks(tabs: Tab[]): Promise<boolean> {
  for (const tab of tabs) {
    if (tab.kind === "terminal" && !(await runTerminalCloseSink(tab))) {
      return false;
    }
  }
  return true;
}

/// Broadcast input is deliberately window-scoped. The target ids in
/// `broadcastTargetIds` are resolved only through this JS window's
/// `layout` registry (`allTerminalTabs()`), even though terminal
/// session data is persisted per `w=<window-label>` and multiple
/// windows can share a chan-server. A sink whose id is not present
/// in the current layout is skipped silently; do not fan out by sink
/// id alone or via a server-side bus without preserving this boundary.
export function broadcastTerminalInput(
  sourceTab: TerminalTab,
  data: string,
  binary = false,
  interrupt = false,
): void {
  if (!sourceTab.broadcastEnabled) return;
  // `terminalBroadcastMemberIds` already scopes to the source's group;
  // the group re-check below is defensive (a member could change group
  // between resolution and fan-out, though group change requires restart).
  const targets = new Set(terminalBroadcastMemberIds(sourceTab));
  if (targets.size === 0) return;
  const group = terminalTabGroup(sourceTab);
  for (const tab of allTerminalTabs()) {
    if (tab.id === sourceTab.id || !targets.has(tab.id)) continue;
    if (terminalTabGroup(tab) !== group) continue;
    terminalInputSinks.get(tab.id)?.(data, binary, interrupt);
  }
}

type CloseTabsOptions = {
  force?: boolean;
  /// The close op this close is a step of, which the close barrier lets
  /// through (`closeBarrierRefuses`).
  byOp?: string;
};

type ClosePaneOptions = CloseTabsOptions & {
  /// With `force`, leave each file tab's live session to its host's lingering
  /// release, as a close that is not forced does. For a caller that has made
  /// its own check and forces the close only so nothing asks twice: what an
  /// editor takes after that check still reaches its authority.
  linger?: boolean;
};

type CloseTabOptions = CloseTabsOptions & {
  /// What the caller of a forced close knows of the tab's file, which a
  /// draft's reopen follows. Left out, the file is where it was, since a
  /// forced close runs no draft flow. `gone`: the path was deleted, so the
  /// reopen mints a new draft. `moved`: the tab went to another window, which
  /// holds the draft now, so this window did not close it and keeps nothing
  /// of it to reopen.
  file?: "gone" | "moved";
};

type DraftCloseDecision =
  | { action: "cancel" }
  | { action: "discard" }
  | { action: "save"; target: string };
type DraftPromotionSink = (path: string) => void | Promise<void>;

const draftPromotionSinks = new Set<DraftPromotionSink>();

export function registerDraftPromotionSink(
  sink: DraftPromotionSink,
): () => void {
  draftPromotionSinks.add(sink);
  return () => {
    draftPromotionSinks.delete(sink);
  };
}

function notifyDraftPromoted(path: string): void {
  for (const sink of draftPromotionSinks) {
    void sink(path);
  }
}

// The draft-CLOSE modal (close a draft tab: name a destination + Save,
// or Discard). This modal is the close path only; the explicit
// "Save to Workspace" action uses `saveDraftTabToWorkspace` via
// PathPromptModal instead.
export const draftCloseState = $state<{
  open: boolean;
  path: string;
  name: string;
  target: string;
  targetKind: "file" | "folder";
  hasAttachments: boolean;
  /// Why the draft's unsaved text cannot be saved, when it cannot. The
  /// dialog then names no destination and offers Discard and Cancel alone.
  unsavable: string | null;
  error: string | null;
  resolve: ((value: DraftCloseDecision) => void) | null;
}>({
  open: false,
  path: "",
  name: "",
  target: "",
  targetKind: "file",
  hasAttachments: false,
  unsavable: null,
  error: null,
  resolve: null,
});

function uiDraftClose(opts: {
  path: string;
  name: string;
  target: string;
  targetKind: "file" | "folder";
  hasAttachments: boolean;
  unsavable: string | null;
}): Promise<DraftCloseDecision> {
  return new Promise((resolve) => {
    draftCloseState.resolve?.({ action: "cancel" });
    draftCloseState.path = opts.path;
    draftCloseState.name = opts.name;
    draftCloseState.target = opts.target;
    draftCloseState.targetKind = opts.targetKind;
    draftCloseState.hasAttachments = opts.hasAttachments;
    draftCloseState.unsavable = opts.unsavable;
    draftCloseState.error = null;
    draftCloseState.resolve = resolve;
    draftCloseState.open = true;
  });
}

export function resolveDraftClose(action: "cancel" | "discard" | "save"): void {
  const r = draftCloseState.resolve;
  if (!r) return;
  const target = draftCloseState.target.trim();
  if (action === "save" && target.length === 0) {
    draftCloseState.error = "Choose a destination path";
    return;
  }
  if (action === "save") {
    void resolveDraftSave(r, target);
    return;
  }
  draftCloseState.resolve = null;
  draftCloseState.open = false;
  draftCloseState.error = null;
  r({ action });
}

/// Answer the Close Draft dialog with its destination once the backslash rule
/// has passed it: the promotion creates the destination, so its typed path is
/// held to the rule as a path typed anywhere else is. The rule reads the
/// tree, which lives in the store, and may wait for a listing; the dialog
/// stays open meanwhile, and a refusal shows in it. An answer given while the
/// rule waited stands.
async function resolveDraftSave(
  r: (value: DraftCloseDecision) => void,
  target: string,
): Promise<void> {
  // Lazy import to break the eager cyclic dependency with store.svelte.
  const { backslashRefusal } = await import("./store.svelte");
  const refusal = await backslashRefusal(target);
  if (draftCloseState.resolve !== r) return;
  if (refusal) {
    draftCloseState.error = refusal;
    return;
  }
  draftCloseState.resolve = null;
  draftCloseState.open = false;
  draftCloseState.error = null;
  r({ action: "save", target });
}

/// A terminal whose close kills a running session: both kill paths, the
/// mounted tab's `close` frame and the close route for a tab with no mounted
/// component, key on the session id, so the confirm asks exactly for those. A
/// tab whose shell exited, or that never started, holds no session id and
/// runs nothing.
function isLiveTerminal(t: Tab): boolean {
  return t.kind === "terminal" && !!t.terminalSessionId;
}

function isDraftTab(t: Tab): t is FileTab {
  return t.kind === "file" && isDraftPath(t.path);
}

/// Directory prefix for promote-target defaults: "" in a workspace window
/// (targets resolve at the workspace root, as they always have) and the
/// home dir in a standalone window, whose targets are wire paths over the
/// machine root where "" would mean `/`.
function promoteDefaultPrefix(): string {
  if (windowCaps.workspace) return "";
  const home = filesContext.current?.homeWire ?? "";
  return home ? `${home}/` : "";
}

/// User-facing name of the place a promoted draft lands: the workspace in
/// a workspace window, the plain disk in a standalone one. Workspace copy
/// must stay byte-identical.
function promoteDestinationNoun(): string {
  return windowCaps.workspace ? "workspace" : "disk";
}

/// Whether a draft is saved by naming the folder it goes into. A workspace's
/// server takes a file path for every draft: a draft with attachments goes
/// into a folder it names after that file's stem. A standalone window's
/// server takes the folder itself for such a draft.
function promotesByFolder(info: { has_attachments: boolean }): boolean {
  return info.has_attachments && !windowCaps.workspace;
}

function draftDefaultTarget(
  info: { name: string; has_attachments: boolean },
  sourcePath: string,
): string {
  if (promotesByFolder(info)) return info.name;
  // Keep the draft's own extension so a diagram promotes to
  // `<name>.excalidraw`, not a mis-extensioned `.md` holding scene JSON.
  // Default to `.md` when the primary file carries no extension.
  const dot = sourcePath.lastIndexOf(".");
  const slash = sourcePath.lastIndexOf("/");
  const ext = dot > slash ? sourcePath.slice(dot) : ".md";
  return `${info.name}${ext}`;
}

/// The file the editor follows after a promotion. A workspace's server names
/// the primary it wrote, whatever that file is called. On the path-only wire
/// a directory promotion answers the directory, whose primary is its
/// `draft.md`.
function promotedEditorPath(promoted: DraftPromoteResponse): string {
  if (promoted.primary) return clientPathOf(promoted.primary);
  if (promoted.mode === "file") return promoted.path;
  const dir = promoted.path.replace(/\/+$/, "");
  return dir ? `${dir}/draft.md` : "draft.md";
}

/// Where a promotion landed, as a person reads it: the file, or the
/// directory a draft with attachments was saved into.
function promotedDestination(promoted: DraftPromoteResponse): string {
  return promoted.target ?? promoted.path;
}

/// Move a tab that holds text past its base, or the unsaved mark, to `path`,
/// where its draft was saved, keeping that text: nothing is read over it, and
/// its next save meets the file that is there now. A Reload still reading the
/// draft ends here (`endLoadKeepingText`).
function followKeepingText(t: FileTab, path: string): void {
  if (t.loading) endLoadKeepingText(t, `Reload of ${t.path} ended: the draft was saved to ${path}. The tab keeps its text.`);
  t.path = path;
  t.fileMissing = null;
  t.error = null;
}

/// End the load running on `t`, a tab that holds text past its base or the
/// unsaved mark and is leaving the path the load reads: the install would
/// put that path's text over text the file is not known to have, and name
/// that file on a tab no longer on it. The tab keeps its text, saved text,
/// marks and tokens, as after a read that failed, and the status line says
/// `why`.
function endLoadKeepingText(t: FileTab, why: string): void {
  endTabLoad(t.id);
  // A choice of Overwrite made while the load ran ends where the load
  // does, as the load's own end would have ended it.
  overwritePending.delete(t.tabLifetimeId);
  t.loading = false;
  t.loadProgress = undefined;
  // A save asked for while it read said the file is still loading.
  t.error = null;
  notify(why);
}

/// Follow a promoted draft's tab to `path`, the file the draft became: a
/// clean buffer is read again from there, and one that holds unsaved text,
/// loading or not, moves with that text (`followKeepingText`). The test runs
/// before the first await, so a caller that loops over tabs decides each
/// one as it calls.
async function reloadPromotedDraftTab(tab: FileTab, path: string): Promise<void> {
  const found = findFileTabById(tab.id);
  if (!found) return;
  if (holdsUnsavedText(found.tab)) {
    followKeepingText(found.tab, path);
    return;
  }
  const pathKind = classifyPath(path);
  found.tab.fileKind =
    pathKind === "document" || pathKind === "text" ? pathKind : "document";
  found.tab.path = path;
  found.tab.mode = defaultModeForPath(path, found.tab.fileKind);
  found.tab.loading = true;
  found.tab.error = null;
  found.tab.fileMissing = null;
  found.tab.fsWritable = true;
  await loadTabContent(found.tab.id, path);
}

function closeRisk(t: Tab): "live-terminal" | null {
  if (isLiveTerminal(t)) return "live-terminal";
  return null;
}

function namedSaveError(t: FileTab, reason: string | null | undefined): string {
  return typeof reason === "string" && completeSaveSentences.has(reason)
    ? `${tabLabel(t)}: ${reason}`
    : `${tabLabel(t)} was not saved because ${reason}.`;
}

/// What a close tells the user of the tabs whose save was refused, file
/// names first, one reason when there is one tab.
function notSavedSentence(refused: FileTab[]): string {
  if (refused.length === 1) {
    const t = refused[0]!;
    const reason = t.loading
      ? "it is still loading from disk"
      : t.fileMissing ? "its file was moved or deleted" : t.saveError;
    return `${namedSaveError(t, reason)} Its changes will be lost.`;
  }
  const names = refused.map((t) => tabLabel(t));
  const last = names.pop()!;
  return `${refused.length} files were not saved: ${names.join(", ")} and ${last}. Their changes will be lost.`;
}

/// What a close tells the user of the tabs whose file went while they hold
/// text they read saved: each may hold the only copy of that text.
function onlyCopySentence(tabs: FileTab[]): string {
  if (tabs.length === 1) {
    return `${tabLabel(tabs[0]!)} may hold the only copy of its text: its file was moved or deleted. Its text will be lost.`;
  }
  const names = tabs.map((t) => tabLabel(t));
  const last = names.pop()!;
  return `${tabs.length} files were moved or deleted: ${names.join(", ")} and ${last}. Their tabs may hold the only copy of their text, which will be lost.`;
}

/// What a close tells the user of the tabs whose file a check has not
/// answered for while they hold text they read saved: the file may be gone,
/// and each may hold the only copy of that text.
function uncheckedSentence(tabs: FileTab[]): string {
  if (tabs.length === 1) {
    return `${tabLabel(tabs[0]!)} may hold the only copy of its text: its file may be gone, and the check could not read it. Its text will be lost.`;
  }
  const names = tabs.map((t) => tabLabel(t));
  const last = names.pop()!;
  return `${tabs.length} files may be gone, and the check could not read them: ${names.join(", ")} and ${last}. Their tabs may hold the only copy of their text, which will be lost.`;
}

/// Ask whether to throw away the text of tabs whose save left them unsaved.
function confirmCloseWithoutSaving(refused: FileTab[]): Promise<boolean> {
  return confirmCloseLosing(notSavedSentence(refused));
}

/// Ask whether to close tabs and lose the text `message` names.
function confirmCloseLosing(message: string): Promise<boolean> {
  return uiConfirm({
    title: "Close without saving?",
    message,
    confirmLabel: "Close without saving",
    cancelLabel: "Keep editing",
    destructive: true,
  });
}

const CLASSIC_SAVE_FAILURE_PREFIX = "the save request failed (";
const DRAWING_PARSE_FAILURE_PREFIX = "the drawing does not parse (";

function classicSaveFailure(error: unknown): string {
  return `${CLASSIC_SAVE_FAILURE_PREFIX}${(error as Error).message})`;
}

/// Puts a failed save on `live`'s save line, unless a load since made a pump its writer (`pumpedLoad`): the failure is then of a classic write of an earlier load, and nothing of the pump would ever clear it. Nor on a board stopped for its life (`boardStopStands`), which holds every write asked once it stopped, so the failure is of a write admitted before the stop, whose line it keeps. The line is the unflushed write's own only where `error` is that write's failure (`unflushedWriteLines`); any other failure said here takes the line from it, in the same words or not. That takes only a line of `live`'s own life: a caller that finds the layout holds no tab of the write's life says the failure on its closed copy, and a tab reopened under the id keeps its own write's entry for its own flush.
function sayClassicSaveFailure(live: FileTab, error: unknown): void {
  if (pumpedLoad(live) || boardStopStands(live)) return;
  live.saveError = classicSaveFailure(error);
  const unflushed = unflushedWriteLines.get(live.id);
  if (unflushed !== undefined && unflushed.error === error && unflushed.lifetime === live.tabLifetimeId) unflushed.line = live.saveError;
  else if (unflushed?.lifetime === live.tabLifetimeId) unflushedWriteLines.delete(live.id);
}

/// The classic write of each tab's text that a live session took and could not write to the file, naming the version it holds the text at (the accepted `write_unflushed` refusal), by tab id: the life it was of, its failure, and the save line that failure put on the tab (`sayClassicSaveFailure`), null until said. The session holds the sent text, so the flush that ends the tab's unsaved mark writes it, and that line goes with the mark (`endUnsavedMark`). A failure said since, of another write and in the same words or not, holds the line in its stead, and a line anything else wrote since is not that write's: either stays.
const unflushedWriteLines = new Map<string, { lifetime: string; error: unknown; line: string | null }>();

/// What the save line says of a close's save attempt that met the write
/// conflict, which opens no dialog. It reads as a failed save, so the next
/// accepted write clears it.
const WRITE_CONFLICT_ON_CLOSE = `${CLASSIC_SAVE_FAILURE_PREFIX}the file changed on disk since this tab read it)`;

async function confirmCloseTabs(
  tabs: Tab[],
  opts?: CloseTabsOptions,
): Promise<boolean> {
  if (opts?.force) return true;
  if (tabs.some(isDraftTab)) {
    notify("Close Drafts individually to save or discard them");
    return false;
  }
  // Tabs whose save refused their buffer. Whether that buffer is thrown
  // away is the user's answer, asked once for all of them below.
  const refused: FileTab[] = [];
  // Tabs whose file went that hold text they read saved, which may be its
  // only copy (`holdsMissingFileText`), and tabs whose file a check has not
  // answered for (`holdsUncheckedFileText`): asked about in the same
  // question.
  const onlyCopy: FileTab[] = [];
  const unchecked: FileTab[] = [];
  for (const tab of tabs) {
    if (tab.kind !== "file") continue;
    sendTabEdits(tab.id);
    // A load reads into a buffer of its own, so a loading tab still holds
    // its text until the install, and a read that fails leaves it there. It
    // runs no save, since a save over a load writes nothing, and its close
    // asks as for a save that left the tab unsaved.
    if (tab.loading) {
      if (holdsUnsavedText(tab)) refused.push(tab);
      else if (holdsMissingFileText(tab)) onlyCopy.push(tab);
      else if (holdsUncheckedFileText(tab)) unchecked.push(tab);
      continue;
    }
    if (!isDirty(tab)) {
      if (holdsMissingFileText(tab)) onlyCopy.push(tab);
      else if (holdsUncheckedFileText(tab)) unchecked.push(tab);
      continue;
    }
    // The save takes a turn or more, so `tab` is not necessarily the object
    // the layout holds afterwards: a message written on the old one is never
    // shown, and the dirtiness re-read asks a copy the save never stamped.
    try {
      await performSave(tab);
    } catch (e) {
      const live = tabOfLife(tab) ?? tab;
      sayClassicSaveFailure(live, e);
    }
    const live = tabOfLife(tab);
    if (live === null) {
      // The tab closed while its save ran: nothing of it is left to ask of.
      if (liveFileTabById(tab.id) === null) continue;
      // Another tab opened under its id: this consent read and saved nothing
      // of that one, so it is given for neither.
      notify(`${tabLabel(tab)} was closed and opened again while it was saved. Close again to decide about it.`);
      return false;
    }
    // A load that began while the save waited holds the tab's text until its
    // install, as one that was reading before the close does, and reads as
    // not dirty meanwhile: the close asks of it the same way.
    if (live.loading && holdsUnsavedText(live)) {
      refused.push(live);
      continue;
    }
    if (!isDirty(live)) {
      if (holdsMissingFileText(live)) onlyCopy.push(live);
      else if (holdsUncheckedFileText(live)) unchecked.push(live);
      continue;
    }
    // Still dirty with no refusal once the tab's save has ended: a conflict
    // opened its own dialog, a live session refused the buffer and wrote no
    // reason, the save was paused by an outage, or an edit landed during the
    // write. The close is refused, as for any tab a save leaves dirty. A tab
    // whose file is gone has nowhere to save to, which the question names.
    if (!live.saveError && !live.fileMissing) return false;
    refused.push(live);
  }
  const lost = [
    ...(refused.length > 0 ? [notSavedSentence(refused)] : []),
    ...(onlyCopy.length > 0 ? [onlyCopySentence(onlyCopy)] : []),
    ...(unchecked.length > 0 ? [uncheckedSentence(unchecked)] : []),
  ];
  const risky = tabs.filter((t) => closeRisk(t) !== null);
  if (risky.length === 0 && lost.length === 0) return true;
  const terminals = risky.filter((t) => closeRisk(t) === "live-terminal");
  const parts: string[] = [];
  if (terminals.length > 0) {
    parts.push(
      terminals.length === 1
        ? `${terminalTabName(terminals[0] as TerminalTab)} is still running`
        : `${terminals.length} live terminals are still running`,
    );
  }
  if (lost.length > 0 && parts.length > 0) {
    // Two kinds of thing end here, so the title and the buttons name
    // neither; the message says both.
    return uiConfirm({
      title: "Close tabs?",
      message: [...lost, ...parts.map((part) => `${part}.`)].join(" "),
      confirmLabel: "Close",
      destructive: true,
    });
  }
  if (lost.length > 0) return confirmCloseLosing(lost.join(" "));
  return uiConfirm({
    title: "Close tab?",
    message: `${parts.join(" and ")}. Close anyway?`,
    confirmLabel: "Close",
    destructive: false,
  });
}

/// Fetch a file tab's content from disk and write it into the
/// (proxied) pane state. Resolves the proxied reference each time it
/// touches the tab: in Svelte 5, mutations through the original
/// object literal don't propagate to the array element.
const tabLoadVersions = new Map<string, number>();

/// The generation of the last load begun for tab `tabId` (`tabLoadVersions`), undefined before its first. A read of the tab's file asked under one generation says nothing of the text a load begun since read or installed, as a file check's read is bound.
export function tabLoadOf(tabId: string): number | undefined {
  return tabLoadVersions.get(tabId);
}

/// The load whose text each tab holds, by tab id: the generation (`tabLoadVersions`) of the last load that installed into it. A read that fails, is cut off or is superseded installs nothing and leaves this as it was, so a classic write built over the buffer such a read left is still that buffer's write (`classicWriteAdmitted`).
const tabInstalledLoads = new Map<string, number>();

/// The load whose text tab `tabId` holds (`tabInstalledLoads`), undefined before any installed. A read of the tab's file asked while a load was already reading says nothing of the text that load installs once it is answered, which `tabLoadOf` alone, counted as the load began, does not tell.
export function tabInstalledLoadOf(tabId: string): number | undefined {
  return tabInstalledLoads.get(tabId);
}
const tabLoadControllers = new Map<string, AbortController>();
/// Tabs whose last read failed for a reason other than a missing file while
/// they held no buffer, as a first open does. Such a tab's buffer is not the
/// file; its `error` replaces the editor until a complete load gives it a
/// buffer to show.
const tabLoadFailures = new Set<string>();
/// The open of a new tab whose caret still waits for its read to end, by
/// tab id (`landAtTopAfterLoad`). A caret command for the tab in
/// the meantime, from another open of it or any other caller, takes the
/// claim away: the newest request decides the caret, whichever finishes
/// last.
const openCaretClaims = new Map<string, symbol>();
/// The file a running re-open by a pick reads, by tab id: what ends that
/// load names it, where the tab's own path says nothing of it.
const tabLoadReopens = new Map<string, string>();

/// Whether `t` holds a buffer of its own: text, a saved text, a file token, the unsaved mark or the text of a load it installed, empty as that may be. A tab opened to load (a first open, a restored layout) holds none of these until its load installs them, whether or not it was told meanwhile that its file is gone.
function holdsOwnBuffer(t: FileTab): boolean {
  return t.content !== "" || t.saved !== "" || t.savedMtimeNs != null || t.savedMtime != null ||
    t.authorityVersion != null || t.unresolvedLiveSave === true || t.openedEmpty !== undefined;
}

/// Whether `t` holds a buffer that a load must not touch before its read is whole: one of its own (`holdsOwnBuffer`) or a missing state.
function holdsBuffer(t: FileTab): boolean {
  return holdsOwnBuffer(t) || t.fileMissing !== null;
}

/// Whether `t` holds text the file is not known to have: text past the base
/// it names, or the unsaved mark. `isDirty` asks this of a tab that is not
/// loading. A loading tab holds its buffer until the load's install, so what
/// would remove a tab or put a read over its text asks this too, loading or
/// not: a close (a draft's included), a move to another window, a layout
/// reconcile, a draft's promotion, a rename, a replace's reload, and the
/// missing panel's choice between Save here and the re-opens.
///
/// A tab a pump holds reads its pump's reading instead: unsaved while anything it holds is unsettled or failed, whatever its text and saved text say (`replicaReadingOf`).
export function holdsUnsavedText(t: FileTab): boolean {
  const reading = replicaReadingOf(t);
  if (reading !== null) return reading.status !== "saved";
  return t.content !== t.saved || t.unresolvedLiveSave === true;
}

/// The text `t` knows its file to hold: a pumped tab's is the server's text its replica last took (`replicaSynced`), null while it holds none, which no text equals; any other tab's is its saved text.
function fileTextOf(t: FileTab): string | null | undefined {
  const synced = pumpedLoad(t) ? replicaSynced(t.id) : undefined;
  return synced === undefined ? t.saved : synced;
}

/// How a load ended: it installed the file's text (or, where it found no file at a tab that had nothing of its own, a closed page's copy of that text whose pump looks the file up, `followFromCopy`), found the file gone, failed another way with the tab left as it was, found the tab's text edited while it read and installed nothing, kept the tab's text (a file back at the path of a missing tab whose text may be its only copy, with other text in it, `fileBackUnderText`; or text the person was told stays available as a recovery copy, which could not be kept), was ended by a newer load or the tab's close, or, for a load reserved to verify a saved file alone, read a file no pump could hold the tab's text over and left the tab as it was ("ineligible").
export type LoadEnd = "installed" | "missing" | "failed" | "edited" | "kept" | "ended" | "ineligible";

/// A load reserved to verify the file at a Save here's path (`loadTabContent`'s `verify`). `read` hears, once the load has read the file, whether the file holds T, the text the tab's hub holds as the load installs. `failed` hears why a read that found neither a file nor its absence failed, in place of the status line: what the Save here says of its outcome names it.
interface VerifyingLoad {
  read(holdsText: boolean): void;
  failed(reason: string): void;
}

/// The load of each tab whose sweep of the recovery copies runs now, by tab id and load counter. The pump that load bound starts only once that sweep has ended.
const sweepsRunning = new Map<string, number>();
/// The load of each tab whose pump a newer load, which installed nothing, left to start once that load's sweep ends, by tab id and load counter. A load that begins, or the end of the tab's loads, drops it.
const startsAfterSweep = new Map<string, number>();

/// A streamed read that receives nothing (no meta, no chunk) for this long
/// is aborted and fails as a failed read, so a load whose server or link
/// went silent ends with the tab's text kept and editable. A large file that
/// keeps arriving is not cut off.
export const TAB_LOAD_STALL_MS = 30_000;

/// A load that re-opens a missing file's tab on another file, the one a pick
/// chose: the path it reads is not the tab's own until its install moves the
/// tab there, with this kind and mode.
type LoadReopen = { fileKind: FileKind; mode: Mode };

/// End the load running for `tabId`: its tab has left the layout, or has
/// left the path the load reads while it holds text the load's install would
/// replace (`endLoadKeepingText`).
///
/// The load cannot decide this itself. It finds out that its tab is gone on
/// its next callback, which is whenever the server sends the next chunk and
/// may be never, so a read parked mid-stream outlives the close: it holds a
/// connection nobody is waiting for, and a reopen puts the same tab id back
/// within reach of it. The completion then writes a download the user
/// cancelled over whatever that id holds now. A tab that moved is still
/// there, so nothing the load sees tells it that its read is of another path
/// than the tab's.
///
/// Retiring the generation is what closes that second door, and it moves
/// forward rather than being deleted: a later load for the same id counts up
/// from here, so it can never land on the number a parked read is still
/// carrying.
function endTabLoad(tabId: string): void {
  diskChoices.delete(tabId);
  startsAfterSweep.delete(tabId);
  tabLoadControllers.get(tabId)?.abort();
  tabLoadControllers.delete(tabId);
  tabLoadFailures.delete(tabId);
  tabLoadReopens.delete(tabId);
  tabLoadVersions.set(tabId, (tabLoadVersions.get(tabId) ?? 0) + 1);
}

/// What the save line says of a tab whose file came back with other text.
const FILE_BACK_REASON = "a file is back at this path with other text; a save meets it as a conflict";

/// A load found a file back at `path`, where a tab missing it holds text that
/// may be its only copy (`holdsOnlyCopyText`), and other text in that file,
/// and the person had not chosen the file's text over the tab's. The tab is
/// no longer missing its file and keeps its text, base and tokens, marked
/// unsaved: a save meets the file as the write conflict, a session that
/// takes the tab asks which text to keep, and a close asks.
function fileBackUnderText(t: FileTab, path: string): void {
  t.fileMissing = null;
  t.error = null;
  withholdLiveSave(t, FILE_BACK_REASON);
  notify(`${path} is back with other text. The tab keeps its text, unsaved.`);
}

/// The read goes into a buffer of the load's own, never into the tab: the
/// text, the saved text, the tokens and the marks are installed in one step,
/// and only once the read is whole. A read that fails, ends before its last
/// line or is cut off installs nothing, so a Reload that does not complete
/// leaves the tab's text, saved text, unsaved mark, tokens and recovery copy
/// as they were, and a later save sends the text the tab showed under the
/// token it had, never a part of the file. While it reads, the tab is
/// loading: its editor is read-only and shows progress over the text it
/// had, and a first open shows progress over no text. A read that receives
/// nothing for `TAB_LOAD_STALL_MS` fails the same way. A tab whose text
/// changed while it read, to text past the base it names, takes nothing
/// either: that text descends from the tab's base, not from the read.
///
/// A re-open (`reopen`) reads another path than the tab's: the tab keeps its
/// own path, kind, mode and missing state while it reads, and the install
/// moves it to `path` in the same step as the text, so a load that
/// supersedes this one reads the tab's own path, and one that installs
/// nothing leaves the tab where it was.
///
/// `askedOver` is the text the load was asked over where that is not the
/// tab's text as the load begins: a Reload that first asked the resolve
/// route left the editor writable while that request was out, and what was
/// typed then is text past the tab's base, which this load's install must
/// not replace.
///
/// A load that finds a file back at the path of a tab missing it, whose text
/// may be its only copy (`holdsOnlyCopyText`), and other text in that file,
/// installs nothing unless the person chose the file's text over the tab's
/// (`replacesOnlyCopy`: a Reload or a re-open the person was asked about):
/// the tab keeps its text (`fileBackUnderText`). One that finds the tab's own
/// text there installs it, as any load does.
///
/// A load reads the path its tab is at. One asked for a path the tab has left
/// (a Reload whose request to the resolve route was out across a rename, and
/// which then falls back to a load) is over before it begins: the file at
/// that path is not the tab's, so its text is not installed, its absence
/// marks nothing, and nothing of the tab is touched, neither its session nor
/// a load that is reading the tab's own path.
///
/// A read is of the file at the path as the load began. A rename the tab follows while it reads as loading ends the load or starts a newer one (`followRenameWhileLoading`). One it follows after it stopped reading as loading with the read still out (a word that its file is gone ends that state, and a load that began over input in progress never starts it) ends nothing where the tab holds a buffer of its own (one that holds none is read again where the file now is, `rekeyEntry`), and a second one can bring the tab back to the path, where it is at the file that rename moved there. So a load whose tab has followed a rename since it began (`renamesFollowed`) ends once its read answers, whatever the answer: nothing is installed, marked missing, told to `verify` or said, the tab keeps its text, saved text, tokens, missing state, hub, pump and copy, and the load lets go of its turn at the path and its controller as any load that ends does. At that point it holds no allocator lease and no retained copy: both are taken later, on the way to the install.
///
/// `keepsReplaced` says the person was told the text this load replaces stays available as a recovery copy. The tab's own copy belongs to its lifetime, which removes it once the tab holds the file's text, so the install waits on a copy no lifetime owns (`retainCopy`), proved stored just before it. Where none can be proved the load installs nothing and the tab keeps its text ("kept").
///
/// A load the person did not choose over the tab's text (no `askedOver`, `replacesOnlyCopy`, re-open or `chosen`) does not make a pump the writer of a tab that holds classic unsaved text: it ends "edited", with the text stored and kept (`installTabDoc`). `chosen` says the person chose the file's text over the tab's where nothing else does (the write conflict's Reload).
///
/// Whether the page has opted out of live sync is asked once, as the load starts (`liveSyncOptedOut`), and that answer decides the load's turn at its path, its allocator lease and its install alike: a key stored or removed while the read is out changes the next load, never this one, so no load installs a pump under an allocator it did not lease.
///
/// A load that may install a pumped hub takes its turn among the loads of its path as it starts (`beginLoadSlot`). Once it has installed one and written the tab's fields, it sweeps the recovery copies left at the path with the tab still loading (`sweepAtInstall`), where a closed page's copy of the tab's text may resume into the hub. Only then does the tab stop loading and its pump start, so nothing dials before the sweep ends. A load a newer one superseded during the sweep ends without starting its pump; the newer load, however it ends, starts the one the tab's hub is bound to, but never before the sweep of the load that bound it has ended: where a newer load that installed nothing ends while that sweep still runs, the earlier load starts its own pump once its sweep is over (`startsAfterSweep`).
///
/// `verify` reserves the load to verify the file at a Save here's path: it keeps T, the text the tab's hub holds as it installs, whatever the read found or the person typed while it ran, and tells `verify.read` whether the file it read holds T. Where the file holds T the load installs it as any load does; otherwise it installs T over no server base, so the first attach answer can only be a snapshot. Either way its pump checks that first answer against T and asks where the file holds other text, the tab's copy keeps T until that answer settles, and no copy left at the path resumes into it. Its install throws no run away, so the copy that held T before it stays until a proved copy under its allocator replaces it. It installs a pumped hub or nothing: where the file it read is not editable, T is over that file's budget, or no pump would hold the install (`installTabDoc`'s "ineligible"), it ends "ineligible" and the tab keeps its text, saved text, missing state, unsaved mark, hub, pump and copy. Its read is the one read of the path a Save here makes, on a tab already missing its file: one that finds no file ends "missing" with nothing marked, and one that fails tells `verify.failed` why and says nothing on the status line.
///
/// A replacement the person chose throws away what the pump before had not confirmed. The lease's commit is told of it (`AllocatorLease.commit`): its own allocator's numbers, proved spent where its copy cannot be removed, and the runs it carried under other ids (a resumed copy's), whose spent records are proved under the names the lifetime holds, and owed, with each name kept, until storage takes them.
///
/// `check` is the watcher's check of the file that this load answers (`resolveMissingFileCheck`). The load acts on its read only while that check is still the tab's latest (`ownsFileCheck`): one answered or taken over while the load read (the watcher's word that the file is back, a later word or check) may be newer than the read. A read that finds the file then installs nothing, and leaves the tab's text, banner and missing state as they are; a 404 marks nothing and follows no copy, and one whose claim of a copy was waiting as the check ended binds none and marks nothing; and a read that fails says nothing where the tab held a buffer (a tab with none shows the failure, having nothing else to show). A tab told since the check began that its file is gone (`markedMissingSince`) keeps that word, which may be newer than the read: nothing is installed, marked or said over it. A pump or a live session that took the tab while the load read speaks for its path: the word passes to it (`wordPassesToLiveWriter`), and the check ends with nothing installed, marked or said.
///
/// A load that may be pumped whose read finds no file, at a tab that had no hub, no bound pump and no buffer as it began (a first open, a restored layout), may have a closed page's copy of the file to follow it from: the file may have moved while no page held it. Where every other way a 404 is read has declined (a re-open, the page's own move, a verifying load, a pump before, a watcher's check taken over), the one such copy at the path is claimed and bound into a hub of the tab's own, and its pump looks the file up before anything else (`followFromCopy`); the load ends "installed", with no file token and the saved text it had. Where none can be, the tab reads missing as for any 404.
async function loadTabContent(
  tabId: string,
  path: string,
  reopen?: LoadReopen,
  askedOver?: string,
  replacesOnlyCopy = false,
  byOp?: string,
  keepsReplaced = false,
  chosen = false,
  verify: VerifyingLoad | null = null,
  check: FileCheck | null = null,
): Promise<LoadEnd> {
  const at = liveFileTabById(tabId);
  if (!at || (!reopen && at.path !== path)) return "ended";
  const choice = beginDiskChoice(at, byOp, at.loading && !holdsBuffer(at));
  // The renames the tab had followed as the load began: its read is of the file that was at the path then.
  const renames = renamesFollowed(tabId);
  // The pump that held the tab's text as the load began, which a read finding no file leaves to speak for it.
  const prior = pumpBindingOf(at) === null ? undefined : pumpFor(tabId);
  const loadVersion = (tabLoadVersions.get(tabId) ?? 0) + 1;
  tabLoadVersions.set(tabId, loadVersion);
  const optedOut = liveSyncOptedOut();
  // This load starts the tab's bound pump itself where it installs nothing.
  startsAfterSweep.delete(tabId);
  tabLoadControllers.get(tabId)?.abort();
  const controller = new AbortController();
  tabLoadControllers.set(tabId, controller);
  // Whether the tab's last read failed while it held no buffer, which a watcher's reload whose check ends while it reads gives back (`showAsBefore`).
  const failedBefore = tabLoadFailures.has(tabId);
  tabLoadFailures.delete(tabId);
  if (reopen) tabLoadReopens.set(tabId, path);
  else tabLoadReopens.delete(tabId);
  // The load replaces the token an Overwrite adopted and the text it would
  // have written over, so a choice made before it ends here. One made while
  // it runs ends where the load does.
  overwritePending.delete(at.tabLifetimeId);
  // Resolve by id across the whole layout, the way the close path does, so a
  // tab finishes its load wherever it now is.
  //
  // Every touch has to re-resolve: a Svelte 5 mutation through the object the
  // load started with does not reach the array element, and moving a tab to
  // another pane or to the other side each replaces that element. Only a
  // pane holds a tab loosely enough to lose it,
  // so a pane is the one thing this must not resolve through. A tab id is
  // unique across the layout and has nothing for a pane to disambiguate.
  //
  // Absence here means the tab is gone for good, not merely elsewhere, and the
  // generation guard is what makes that true: a removal retires it, so a read
  // parked from before cannot resolve whatever holds that id next.
  const live = () => tabLoadVersions.get(tabId) === loadVersion ? tabOfLife(at) : null;
  // Whether the tab held a buffer when the load began: a read that does not
  // complete then leaves it and says so, where a tab with none shows the
  // error in place of the editor.
  let kept = false;
  // What a tab with no buffer showed as the load began: its error, and whether its last read failed (`tabLoadFailures`). A watcher's reload whose check was answered or taken over by the time its read answers installs nothing and marks nothing, so such a tab shows that again (`showAsBefore`), not an empty editor. A load begun since ended this one before its read's answer is taken, and decides what the tab shows.
  let shown: { error: string | null; failed: boolean } | null = null;
  const showAsBefore = (t: FileTab): void => {
    if (shown === null) return;
    t.error = shown.error;
    if (shown.failed) tabLoadFailures.add(tabId);
  };
  // Where the tab had no hub, no bound pump and no buffer as the load began: its text then and its lifetime's count of the person's edits, which a read finding no file must find unchanged before a closed page's copy of the file goes in (`followFromCopy`). Null for any other tab, whose 404 takes the paths it always took.
  let cold: ColdStart | null = null;
  // A copy this load bound after a 404 did not end adopted and stored with the load still standing (the load changed once its lease was committed, or the follow threw): the pump it bound is not started.
  let startsNothing = false;
  // The text the load was asked over: the tab's when the load began, or the
  // earlier text its caller names.
  let began: string | undefined;
  // Whether a view of the tab's hub was still composing, or held input it
  // could not read, as the load began.
  let typing = false;
  // What the status line calls this load.
  const verb = reopen ? "Re-open" : "Reload";
  // Set once this load has ended, whichever way. A transport that ignores
  // the abort goes on calling back after that, as it does after a newer load
  // superseded this one (which `live` refuses): those calls write nothing
  // and start no bound, so the bound, cleared at the end, never fires for a
  // load that is over.
  let over = false;
  // This load's turn among the loads of its path for the recovery copies left there, where it may install a pumped hub.
  let slot: LoadSlot | null = null;
  // The stall bound fails the load itself rather than waiting for the abort
  // to end the read, which a transport that ignores the signal never does.
  let stallTimer: ReturnType<typeof setTimeout> | undefined;
  let stalled: (reason: Error) => void = () => {};
  const stall = new Promise<never>((_, reject) => {
    stalled = reject;
  });
  const progressed = (): void => {
    clearTimeout(stallTimer);
    stallTimer = setTimeout(() => {
      controller.abort();
      stalled(new Error(`the server sent nothing for ${TAB_LOAD_STALL_MS / 1000} s`));
    }, TAB_LOAD_STALL_MS);
  };
  try {
    // Taken as the load starts, so the copies at the path go to its loads in the order they started, however their reads end.
    if (loadMayBePumped(path, optedOut)) slot = verify ? beginLoadSlot(tabId, at.tabLifetimeId, loadVersion, path, { verify: true }) : beginLoadSlot(tabId, at.tabLifetimeId, loadVersion, path);
    const start = live();
    if (start) {
      // Every live kind is told that a text tab's load starts. A pump lets go only when its hub does, so nothing of it ends here. A drawing's session is released by its mount, with the linger.
      if (!isExcalidraw(start.path)) releaseDocSessionForTab(tabId, true);
      kept = holdsBuffer(start);
      if (!kept) shown = { error: start.error, failed: failedBefore };
      began = askedOver ?? start.content;
      if (!kept && hubFor(tabId) === undefined && pumpBindingOf(start) === null) cold = { content: start.content, edits: localEditRevision(start.tabLifetimeId) };
      // The read-only state the load starts updates the hub's views, which
      // throws away the input CodeMirror has not read yet (on Android a
      // composition's commit waits for the next frame), so the views read it
      // first. What they read came after the load was asked for, over the
      // text before it, so the install keeps it as text typed during the
      // read. Input still in progress after that (a view composing, or one
      // that could not read) leaves the tab writable under it: the load
      // reads, and ends as a busy hub ends an install, "edited" with
      // nothing installed.
      const hub = hubFor(tabId);
      hub?.drainInput();
      typing = hub?.busy() === true;
      if (!typing) {
        start.loading = true;
        start.loadProgress = { loadedBytes: 0, totalBytes: null };
      }
      start.error = null;
    }
    progressed();
    // A stale answer to a draft's read is decided by the drafts list: a
    // lifetime that is gone fails here as a missing file, one that is alive
    // is read once more.
    const read = await Promise.race([stall, decidingStale(path, () => api.readStream(path, {
      signal: controller.signal,
      onMeta(meta) {
        const t = over ? undefined : live();
        if (!t) {
          controller.abort();
          return;
        }
        progressed();
        if (!typing) t.loadProgress = {
          loadedBytes: 0,
          totalBytes: meta.size ?? null,
        };
      },
      onChunk(_chunk, progress) {
        const t = over ? undefined : live();
        if (!t) {
          controller.abort();
          return;
        }
        progressed();
        if (!typing) t.loadProgress = progress;
      },
    }), () => !over && choice.current() !== null)]);
    const t = choice.current();
    if (!t) return "ended";
    // A tab that followed a rename while the load read, back to this path included, is at the file that rename moved here, which the read is not of. Nothing after this line waits before the install, so nothing is installed, told to `verify` or said.
    if (renamesFollowed(t.id) !== renames) return "ended";
    // A watcher's reload of a board stopped for its life installs nothing, which would end the stop with the buffer: the stop keeps the board's claims, its line and the tab's unsaved mark until the person's own Reload, and the check ends.
    if (check !== null && boardStopStands(t)) return "ended";
    // The watcher's check this load answers was answered or taken over while it read: what ended it may be newer than the read, so nothing is installed, flagged or said, and a tab with no buffer shows what it showed before.
    if (check !== null && !ownsFileCheck(check)) {
      showAsBefore(t);
      return "ended";
    }
    // Nor where the tab was told since the check began that its file is gone: that word may be newer than the read, so the tab stays missing, whether the read found other text or its own.
    if (check !== null && markedMissingSince(check)) return "ended";
    // A pump or a live session that took the tab while the read was out speaks for its path: the word passes to it, and the check ends with nothing installed.
    if (check !== null && wordPassesToLiveWriter(t, check.path)) {
      fileCheckAnswered(tabId);
      return "ended";
    }
    // A load that verifies a saved file keeps T, read as it installs: what the person typed while it read is T too.
    let verifies: string | null = null;
    if (verify) {
      const hub = hubFor(t.id);
      hub?.drainInput();
      verifies = hub === undefined || replicaReadingOf(t) === null ? null : hub.text();
      verify.read(verifies !== null && read.content === verifies);
    }
    // A file that does not hold the kept text names no base T stands on: its first attach answer is a snapshot the pump checks.
    const r: FileResponse = verifies === null || read.content === verifies
      ? read
      : { ...read, content: verifies, mtime: null, mtime_ns: null, authority_epoch: null, authority_version: null };
    // Text past the tab's base reached it while the read ran. It descends
    // from that base, not from the read, so nothing is installed: the tab
    // keeps its text and base, the banner says the file changed where the
    // read found other text, and the next save meets that file as a write or
    // a conflict. A re-open read another file than the tab's, which says
    // nothing of the tab's own. A save asked for during the read ("file is
    // still loading") left nothing to say once it ends.
    const notApplied = (why: string): "edited" => {
      if (!reopen && r.content !== fileTextOf(t)) t.externalChange = true;
      t.error = null;
      notify(`${verb} of ${path} was not applied: ${why}. The tab keeps its text.`);
      return "edited";
    };
    const editedWhileReading = (): "edited" => notApplied("the tab was edited while it read");
    // A view that composes or holds input it could not read refuses the install with no edit made: the input in progress is what keeps the tab's text.
    const editorBusy = (): "edited" => notApplied("the tab's editor held input in progress");
    if (verify && verifies === null) return notApplied("no live sync holds the tab's text");
    // A pumped tab's text also moves by another writer's change, which its pump took from the server and which is no edit of the tab's: only text its pump has not had confirmed is.
    if (!verify && began !== undefined && t.content !== began && (pumpedLoad(t) ? holdsUnsavedText(t) : t.content !== t.saved)) return editedWhileReading();
    if (!reopen && !replacesOnlyCopy && t.fileMissing !== null && holdsOnlyCopyText(t) && r.content !== t.content) {
      fileBackUnderText(t, path);
      return "kept";
    }
    // A load that began over input in progress was never the tab's to take,
    // however that input has ended since.
    if (typing) return editorBusy();
    if (reopen) {
      // A re-open moves the tab only together with an install.
      if (hubFor(t.id)?.busy()) return editorBusy();
      t.path = path;
      t.fileKind = reopen.fileKind;
      t.mode = reopen.mode;
    }
    // Decided on the path and mode the tab now has. A hub whose view still composes, or holds input CodeMirror has not read, takes no install: the text in progress is the person's, as text typed during the read is. So does a pumped hub whose edits the server has not settled, unless the person chose to replace the tab's text (a re-open is asked about first).
    let retained: RetainedCopy | null = null;
    if (keepsReplaced && t.content !== r.content) {
      retained = retainCopy(t);
      if (retained === null) {
        notify(`${verb} of ${path} was not applied: the tab's text could not be kept as a recovery copy. The tab keeps its text.`);
        return "kept";
      }
    }
    // A pumped install numbers under an allocator of its own, leased here and locked before its pump attaches or pushes under it; it becomes the lifetime's copy id only once the install took it, and is given back otherwise. A replacement the person chose throws away what the pump before had not confirmed under its own allocator, which the commit says. A verifying load throws nothing away: Save here proved those runs spent before its create, and the copy before, which holds T, stays until a proved copy under the new allocator replaces it.
    const discard = replacesOnlyCopy || reopen !== undefined;
    const lease = loadsPumped(optedOut) ? leaseAllocator(t.tabLifetimeId) : null;
    const thrownAway = discard && !verify ? unconfirmedUnderAllocator(t) : null;
    const inherited = discard && !verify ? unconfirmedInherited(t) : [];
    // The lease is given back however the install ends, a throw included, so a load that installed nothing holds no lock.
    let doc: ReturnType<typeof installTabDoc> | undefined;
    try {
      doc = installTabDoc(t, r, {
        version: loadVersion,
        discard,
        unsaved: askedOver === undefined && !chosen && replicaReadingOf(t) === null && holdsUnsavedText(t),
        clientId: lease?.id,
        optedOut,
        ...(verifies === null ? {} : { verify: verifies }),
      });
    } finally {
      if (lease !== null) {
        // The inherited runs the install threw away go to the commit with the allocator's own: a copy that stays names them too.
        if ((doc === "created" || doc === "reseeded") && pumpBindingOf(t)?.version === loadVersion) lease.commit(thrownAway, inherited);
        else lease.cancel();
      }
    }
    if (doc === "busy") {
      // The tab keeps its text and its own copy: a copy kept for text that was not replaced would be a second, stale one.
      if (retained !== null) removeCopyKey(retained.key);
      // Said by what held the install (`installTabDoc`): input in progress, the pump's edits the server has not settled, or classic unsaved text a pumped load would drop.
      if (hubFor(t.id)?.busy()) return editorBusy();
      return notApplied(replicaReadingOf(t) !== null ? "the server has not settled this tab's edits" : "the tab holds unsaved text");
    }
    // A verifying load stands only on the pump its own install bound, which checks the first attach answer against T. Without one, the fields below would call T saved over a file that may hold other text, and the tab's copy would go with its unsaved reading.
    if (doc === "ineligible" || (verify !== null && pumpBindingOf(t)?.version !== loadVersion)) {
      if (retained !== null) removeCopyKey(retained.key);
      // A save asked for during the read ("file is still loading") left nothing to say once it ends.
      t.error = null;
      return "ineligible";
    }
    tabInstalledLoads.set(tabId, loadVersion);
    // A hub created or reseeded here wrote the text through its sink.
    if (doc !== "created" && doc !== "reseeded") t.content = r.content;
    t.saved = r.content;
    t.openedEmpty = r.content === "";
    t.savedMtime = r.mtime ?? null;
    t.savedMtimeNs = r.mtime_ns ?? null;
    t.authorityVersion = r.authority_version ?? null;
    t.authorityEpoch = r.authority_epoch ?? null;
    t.diskConflicted = r.disk_conflicted ?? false;
    takeConflictDisk(t, r);
    t.error = null;
    t.fileMissing = null;
    t.fsWritable = r.writable;
    t.refusedUnwritten = false;
    t.unresolvedLivePush = false;
    noteBufferEnded(t.id);
    // Before the load's end lets a live session be taken for the tab again.
    noteBufferReplaced(t);
    // A read that names the file's time gives the tab a token, so a Save
    // here's create only ends, on the tab's own path or a re-open's.
    if (namesFileTime(r)) t.createOnly = false;
    // The person chose the file's text: the mark of the buffer it replaces
    // ends with it.
    endUnsavedMark(t, "chosen");
    // The buffer now matches disk; clear any pending external-change
    // banner (this load IS the reload the user opted into, or a
    // user-initiated replace).
    t.externalChange = false;
    // A classic conflict's question is about a write that is not the tab's to make once a pump is its writer: the dialog does not outlive the load that bound one, or its Overwrite would adopt the dialog's tokens for a write beside the pump.
    if (pumpedLoad(t) && conflictDialog.open && conflictDialog.tabId === t.id) dismissConflict();
    // A pump bound to this load is one its install created or reseeded the hub for.
    if (slot !== null && pumpBindingOf(t)?.version === loadVersion) {
      // The read is over: its stall bound has nothing left to cut.
      clearTimeout(stallTimer);
      sweepsRunning.set(tabId, loadVersion);
      try {
        await sweepCopiesAtInstall(slot, r.content, live, loadVersion, byOp);
      } finally {
        if (sweepsRunning.get(tabId) === loadVersion) sweepsRunning.delete(tabId);
      }
      // A newer load or the tab's close ended this one while the copies were swept: the pump it bound is not started here, unless a newer load that installed nothing left it to start once this sweep ended and the tab still holds it.
      const after = live();
      if (after === null || after.tabLifetimeId !== at.tabLifetimeId) {
        if (startsAfterSweep.get(tabId) === loadVersion) {
          startsAfterSweep.delete(tabId);
          const still = tabOfLife(at);
          if (still !== null && pumpBindingOf(still)?.version === loadVersion) startReplicaSync(still.id);
        }
        return "ended";
      }
    }
    return "installed";
  } catch (e) {
    if (controller.signal.aborted && tabLoadVersions.get(tabId) !== loadVersion) {
      return "ended";
    }
    const t = choice.current();
    if (!t) return "ended";
    // A read that failed or found no file says as little of a tab that followed a rename while it was out: nothing is marked, told to `verify` or said.
    if (renamesFollowed(t.id) !== renames) return "ended";
    if (isMissingFileError(e)) {
      // The file a re-open picked is gone too; the tab is missing its own
      // already, and stays as it was, with nothing left of a save's word
      // that the file is still loading.
      if (reopen) {
        t.error = null;
        notify(`Re-open of ${path} failed: not found. The tab keeps the text it had.`);
      } else if (cutByOwnMove(t, loadVersion)) {
        // The page's own move took the file from this path before the read
        // reached the server, and the move captured this load as it was
        // sent: the file is where the move put it. Nothing is marked, and
        // the tab is read there once the page has followed the move's answer
        // (`rekeyEntry`), or taken up here once the move ends without taking
        // it (`releaseEntries`). A load begun after the send is not one the
        // move was about, and what it finds is the path's.
        t.error = null;
        return "ended";
      } else if (verify !== null) {
        // A load that verifies began on a tab missing its file already, by its pump's word or the page's: that state stays as it was, with what it suggests. Only a save's word that the file is still loading ends with the read.
        t.error = null;
      } else if (prior !== undefined && pumpFor(t.id) === prior && pumpSpeaksForFile(t)) {
        // A reload over a pumped load: the pump still holding the tab's text proves the file gone before the tab reads missing, as for any word of it.
        t.error = null;
        prior.absenceHint();
      } else if (prior !== undefined && pumpFor(t.id) === prior && pumpStoppedByMove(t)) {
        // A pump a move stopped says nothing of whether the file is at the tab's path: the move may have taken it. A mark here would open Save here, whose create can put a second file at this path, so nothing is marked and the stop keeps T, its copy and its offers.
        t.error = null;
      } else if (check !== null && !ownsFileCheck(check)) {
        // The watcher's check this load answers was answered or taken over while it read: what ended it may be newer than this 404, so nothing is marked, and a save's word that the file is still loading ends with the read. A tab with no buffer shows what it showed before.
        t.error = null;
        showAsBefore(t);
      } else {
        let gone: FileTab | null = t;
        if (cold !== null && slot !== null) {
          // The read is over: its stall bound has nothing left to cut.
          clearTimeout(stallTimer);
          // The load's end starts the pump this follow binds only once the follow answers that its copy is adopted and stored: one that gives the copy back, or throws, starts nothing.
          startsNothing = true;
          // The watcher's check this load answers stands for the load across the claim: one answered or taken over while the claim waits binds no copy.
          const liveForCheck = (): FileTab | null => (check === null || ownsFileCheck(check) ? live() : null);
          const followed = await followFromCopy(slot, path, loadVersion, renames, cold, liveForCheck, byOp);
          if (followed === "bound") {
            startsNothing = false;
            return live() === null ? "ended" : "installed";
          }
          if (followed === "given-back") return "ended";
          startsNothing = false;
          // Nor does it mark the tab missing: what ended it while the claim waited may be newer than this 404.
          if (check !== null && !ownsFileCheck(check)) return "ended";
          gone = choice.current();
          if (gone === null || renamesFollowed(gone.id) !== renames) return "ended";
        }
        // A tab told since the check began that its file is gone, before the read answered or while a claim waited, keeps that word as it was said: nothing is marked over it.
        if (check !== null && markedMissingSince(check)) return "ended";
        // A pump or a live session that took the tab meanwhile speaks for its path: the word passes to it, and the check ends with nothing marked.
        if (check !== null && wordPassesToLiveWriter(gone, check.path)) {
          fileCheckAnswered(tabId);
          return "ended";
        }
        markFileMissing(gone);
        // A Reload whose session let go of the file found no disk copy
        // either. Keep its only text under the same check as the read.
        if (askedOver !== undefined) {
          gone.diskConflicted = false;
          withholdLiveSave(gone, FILE_GONE_REASON);
        }
      }
      return "missing";
    }
    // The watcher's check this load answers was answered or taken over while it read: what ended it may be newer than the failure, so a tab that held a buffer hears nothing of it, and its error stays as it was. A tab with none shows the failure, having nothing else to show.
    if (check !== null && !ownsFileCheck(check)) {
      if (kept) return "ended";
    } else if (check !== null && markedMissingSince(check)) {
      // Nor does a tab told since the check began that its file is gone: it shows that word.
      return "ended";
    } else if (check !== null && wordPassesToLiveWriter(t, check.path)) {
      // A pump or a live session that took the tab while the read was out speaks for its path: the word passes to it, and the check ends with nothing said.
      fileCheckAnswered(tabId);
      return "ended";
    }
    const reason = (e as Error).message;
    if (verify !== null) {
      t.error = null;
      verify.failed(reason);
    } else if (kept) {
      // The editor goes on showing the text the tab had, and a save during
      // the read ("file is still loading") left nothing to say once it ends.
      t.error = null;
      notify(`${verb} of ${path} failed: ${reason}. The tab keeps the text it had.`);
    } else {
      t.error = reason;
      tabLoadFailures.add(tabId);
    }
    return "failed";
  } finally {
    over = true;
    clearTimeout(stallTimer);
    try {
      if (tabLoadVersions.get(tabId) === loadVersion) {
        tabLoadControllers.delete(tabId);
        tabLoadReopens.delete(tabId);
        // An Overwrite clicked while the load ran marked a tab whose save
        // builds no write, and the text it chose to write over may not be what
        // the tab holds: the file's text, or a missing file. However the load
        // ended, the tab's next save names what the load left, and so asks
        // again where the file moved on.
        overwritePending.delete(at.tabLifetimeId);
        const t = live();
        if (t) {
          t.loading = false;
          t.loadProgress = undefined;
          // The pump bound to the tab's hub starts once its loading has ended: this load's, or, where this load installed nothing, the one a load it superseded while that load swept the copies bound and never started. Never before the sweep of the load that bound it has ended: one still running starts it as it ends.
          const bound = pumpBindingOf(t);
          if (bound !== null && sweepsRunning.get(tabId) === bound.version) startsAfterSweep.set(tabId, bound.version);
          else if (!startsNothing) startReplicaSync(t.id);
        }
      }
    } finally {
      // The path's copies are offered once the tab reads as loaded.
      if (slot !== null) endLoadSlot(slot);
    }
  }
}

/// The sweep of the recovery copies at a load's path, run once the load has installed a pumped hub and written the tab's fields, with the tab still loading and its pump not started: a copy a closed page left of the tab's text may resume into the hub before anything dials, so its numbers go out under the ids that minted them, never beside them. `live` is the load's own tab while the load stands. The sweep ends however it fails: the tab keeps what the load installed.
async function sweepCopiesAtInstall(slot: LoadSlot, loaded: string, live: () => FileTab | null, version: number, byOp?: string): Promise<void> {
  // The load stands while it is the tab's latest, the tab of its life is still loading under the pump it bound, and no close holds the tab's writes.
  const standing = (): FileTab | null => {
    const t = live();
    if (t === null || !t.loading || pumpBindingOf(t)?.version !== version || closeRefusesWrite(t, byOp)) return null;
    return t;
  };
  const sweep: InstallSweep = {
    slot,
    loaded,
    current: () => standing() !== null,
    resume: (copy, envelope) => {
      const t = standing();
      const loadedReplica = t === null ? undefined : untrack(() => hubFor(t.id))?.replica();
      if (t === null || loadedReplica === undefined || !numbersNothing(loadedReplica) || Object.hasOwn(copy.held, loadedReplica.clientId)) return "busy";
      let replica;
      try {
        // The allocator the load leased, under which nothing is numbered yet, becomes the resumed replica's, from 1, beside every id the copy names.
        replica = restoreFromRecovery(copy, loadedReplica.clientId, envelope.lineage);
      } catch (err) {
        console.error("[chan] a recovery copy could not be rebuilt", err);
        return "busy";
      }
      return resumeTabDoc(t, replica, version);
    },
  };
  try {
    await sweepAtInstall(sweep);
  } catch (err) {
    console.error("[chan] sweeping the recovery copies at a load failed", err);
  }
}

/// A tab with no hub, no bound pump and no buffer as its load began: its text then and its lifetime's count of the person's edits.
interface ColdStart {
  readonly content: string;
  readonly edits: number;
}

/// A load whose read of `path` found no file, where its tab had no hub, pump or buffer as it began (`cold`), has no pump to follow the file with: one a closed page left a copy of, with edits queued, may have moved while no page held it. The one copy at the path that may say where it went is claimed (`claimColdCopy`), restored under an allocator this load leases, never under the copy's own id, with the copy's lineage, into a hub of the tab's own whose budget is the server's write limit (`installColdTabDoc`), and the lease committed where the load's binding stands, as an install commits it, with what the commit sets going held until the claim has adopted the copy (`ColdClaim.bind`). The pump bound there looks the file up at `path` from the copy's history before anything else (`PumpBinding.cold`), and the load's end starts it. "bound": it stands, adopted and stored; "given-back": it was bound but the load no longer stood once the lease was committed, so the copy went back to the offers, or once the copy was adopted, which the tab's lifetime keeps, and the pump is not started; "none": nothing was bound, and the tab reads missing as for any 404.
///
/// The load stands while it is the tab's latest, of the same life, at `path` with no rename followed since it began, still loading, untouched (the text it began with until a hub holds the tab's text, and no edit of the person's counted), and no close holds the tab's writes (its barrier, or a discard of its copies).
async function followFromCopy(
  slot: LoadSlot, path: string, version: number, renames: number, cold: ColdStart, live: () => FileTab | null, byOp?: string,
): Promise<"bound" | "given-back" | "none"> {
  let bound = false;
  const standing = (): FileTab | null => {
    const t = live();
    if (t === null || t.path !== path || renamesFollowed(t.id) !== renames || !t.loading) return null;
    // Untouched: a person's edit moves the count, and any other write of a hub-less tab its text.
    if (localEditRevision(t.tabLifetimeId) !== cold.edits || (!bound && t.content !== cold.content)) return null;
    if (bound && pumpBindingOf(t)?.version !== version) return null;
    if (closeRefusesWrite(t, byOp)) return null;
    return t;
  };
  const claim: ColdClaim = {
    slot,
    current: () => standing() !== null,
    bind: (copy, envelope) => {
      const t = standing();
      if (t === null) return "busy";
      const lease = leaseAllocator(t.tabLifetimeId);
      let made: "created" | "ineligible" | "busy" = "busy";
      let tail: (() => void) | null = null;
      try {
        made = installColdTabDoc(t, restoreFromRecovery(copy, lease.id, envelope.lineage), version);
      } catch (err) {
        console.error("[chan] a recovery copy could not be rebuilt", err);
      } finally {
        // The commit's tail, its write trigger among it, waits for the claim's adoption of the copy, which runs it.
        if (made === "created" && pumpBindingOf(t)?.version === version) tail = lease.commit(null, [], { holdTail: true });
        else lease.cancel();
      }
      if (made !== "created") return "busy";
      bound = true;
      tabInstalledLoads.set(t.id, version);
      // A save asked for during the read ("file is still loading") left nothing to say once the load ends.
      t.error = null;
      return tail ?? "busy";
    },
  };
  if (await claimColdCopy(claim)) return "bound";
  return bound ? "given-back" : "none";
}

/// Whether a freshly loaded replica is still only the load: live from the file's text, its allocator unused, with nothing queued, held, retired, asked or stopped. A copy resumes only into such a one, which it replaces whole.
function numbersNothing(r: Replica): boolean {
  return r.synced !== null && r.stopped === null && r.question === null && r.heldInput === null && r.nextSeq === 1
    && queueOf(r).length === 0 && unprovedRetirements(r).length === 0;
}

/// Peek whether `path` opens as text without downloading it whole. Reuses the
/// server's content gate (`read_text_with_stat`, shared with `cs open`): the
/// stream read emits its meta for a plaintext file -- we abort right after -- and
/// fails with a 415 for a binary one. "error" (a real read failure, e.g. a
/// missing file) lets the caller fall through to a normal open so the editor tab
/// surfaces the actual cause.
async function probeOpenableAsText(
  path: string,
): Promise<"openable" | "binary" | "error"> {
  const controller = new AbortController();
  try {
    await api.readStream(path, {
      signal: controller.signal,
      onMeta() {
        // The server accepted it as text; stop the download here -- the real
        // load re-reads it into the tab.
        controller.abort();
      },
    });
    return "openable"; // a small file finished before the abort landed
  } catch (e) {
    if (controller.signal.aborted) return "openable"; // aborted after meta = text
    if (e instanceof ApiError && e.status === 415) return "binary";
    return "error";
  }
}

/// Open a file in a specific pane. If already open there, just focus.
export async function openInPane(
  paneId: string,
  path: string,
  opts: OpenFileOptions = {},
): Promise<void> {
  if (closeBarrierRefuses({ panes: [paneId] }, opts.byOp)) return;
  const requestedDestination: TabDestination = { paneId, side: opts.side };
  if (!resolveTabDestination(requestedDestination)) return;
  // The extension may not be editable, but the file can still be plaintext (an
  // odd suffix, no extension). Peek the content and let the server's gate
  // decide -- matching `cs open`. Editable-by-extension files skip the peek.
  // A binary file is refused (it stays view-only in the browser/inspector); a
  // real read error falls through to a normal open so the tab shows the cause.
  if (!isEditableText(path)) {
    const probed = await probeOpenableAsText(path);
    // The peek took a round trip, in which a close can have frozen the pane:
    // it captured the pane as it was, and no tab is added to it.
    if (closeBarrierRefuses({ panes: [paneId] }, opts.byOp)) return;
    if (probed === "binary") {
      // Says what happened, not what the file failed to be. "is not a text file"
      // reads as a complaint about the user's file; the editor simply cannot
      // open it, and the browser and inspector still can.
      notify(`'${path}' cannot be opened in the editor`);
      return;
    }
  }
  const destination = resolveTabDestination(requestedDestination);
  if (!destination) return;
  if (destination.paneId !== paneId && closeBarrierRefuses({ panes: [destination.paneId] }, opts.byOp)) return;
  const p = pane(destination.paneId);
  const side = destination.side;
  const tabs = mutablePaneTabs(p, side);
  // A pick the user left, its instruction dismissed or replaced by another
  // status, is over: the file opens beside the missing tab.
  if (pendingMissingFileReopen?.by === "pick" && !missingFileReopenInstructionShows()) {
    pendingMissingFileReopen = null;
  }
  const pendingTabId = pendingMissingFileReopen?.tabId ?? null;
  let pendingReopen =
    pendingTabId === null
      ? undefined
      : tabs.find(
          (t): t is FileTab =>
            t.kind === "file" &&
            t.id === pendingTabId &&
            t.fileMissing !== null,
        );
  if (pendingReopen) {
    const consented = pendingMissingFileReopen?.consented === true;
    pendingMissingFileReopen = null;
    // The install replaces the tab's text, which may be its only copy: the
    // person is asked first, unless the re-open was armed after asking. The
    // question takes a turn, so the tab is looked up again, still missing.
    if (!consented && holdsOnlyCopyText(pendingReopen)) {
      const id = pendingReopen.id;
      const asked = pendingReopen.tabLifetimeId;
      if (!(await askReopenOverText(id))) return;
      // The answer is about the tab that was asked of: another opened under
      // its id since is not replaced, nor is any tab a close froze meanwhile.
      pendingReopen = mutablePaneTabs(p, side).find(
        (t): t is FileTab => t.kind === "file" && t.id === id && t.tabLifetimeId === asked && t.fileMissing !== null,
      );
      if (!pendingReopen) return;
      if (closeBarrierRefuses({ panes: [destination.paneId], lifetimes: [asked] }, opts.byOp)) return;
    }
    // The tab's buffer is the only copy of the missing file's text, and its
    // path is where that text belongs, so the re-open leaves both to the
    // load: the tab stays on its own path, missing, while the picked file is
    // read, and the install moves it to the picked file with that file's
    // text in one step. A load that supersedes this one reads the tab's own
    // path, and a read that installs nothing leaves the tab as it was.
    const pathKind = classifyPath(path);
    // A non-extension-editable file that passed the content peek is source-like
    // (an odd suffix, not markdown), so it opens in source mode, not wysiwyg.
    const fileKind: FileKind = pathKind === "document" || pathKind === "text" ? pathKind : "text";
    pendingReopen.loading = true;
    pendingReopen.error = null;
    if (opts.landAtTop) issueCaretCommand(pendingReopen, 0, 0);
    else if (opts.initialSelection)
      pendingReopen.caret = { ...opts.initialSelection };
    if (opts.focus !== false) {
      setPaneActiveTabId(p, pendingReopen.id, side);
      p.side = side;
      layout.activePaneId = paneId;
      bumpTabFocusPulse();
    }
    await loadTabContent(pendingReopen.id, path, { fileKind, mode: defaultModeForPath(path, fileKind) }, undefined, false, opts.byOp);
    return;
  }
  const existing = tabs.find(
    (t): t is FileTab => t.kind === "file" && t.path === path,
  );
  if (existing) {
    // The tab is kept alive and its editor has latched its mount-time caret,
    // so a reopen must re-drive the caret imperatively (an explicit open lands
    // at top; a search/link reopen jumps to its selection). A plain refocus
    // with no caret intent leaves the caret where the user left it.
    if (opts.focus !== false && opts.landAtTop) issueCaretCommand(existing, 0, 0);
    else if (opts.focus !== false && opts.initialSelection)
      issueCaretCommand(
        existing,
        opts.initialSelection.from,
        opts.initialSelection.to,
      );
    if (opts.focus !== false) {
      setPaneActiveTabId(p, existing.id, side);
      p.side = side;
      layout.activePaneId = paneId;
      bumpTabFocusPulse();
    }
    return;
  }
  // Path-based classification picks the initial mode: markdown-class
  // files start in wysiwyg (the wisp of formatting they carry is
  // worth rendering); arbitrary source / config text starts in source
  // mode (wysiwyg would just render the raw bytes with no visible
  // benefit, plus the menu hides the toggle for text-kind tabs).
  const pathKind = classifyPath(path);
  // A non-extension-editable file that passed the content peek is source-like
  // (an odd suffix, not markdown), so it opens in source mode, not wysiwyg.
  const fileKind: FileKind =
    pathKind === "document" || pathKind === "text" ? pathKind : "text";
  const newTab: FileTab = {
    kind: "file",
    fileKind,
    id: id("tab"),
    tabLifetimeId: newUuid(),
    path,
    content: "",
    saved: "",
    savedMtime: null,
    savedMtimeNs: null,
    authorityVersion: null,
    authorityEpoch: null,
    diskConflicted: false,
    mode:
      opts.mode !== undefined && isModeValidForPath(opts.mode, path, fileKind)
        ? opts.mode
        : defaultModeForPath(path, fileKind),
    loading: true,
    error: null,
    fileMissing: null,
    // A new editor tab opens its available cards on a wide screen; a moved
    // tab keeps its chosen card visibility.
    inspectorOpen: opts.inspectorOpen ?? wideScreen(),
    outlineOpen: opts.outlineOpen ?? (wideScreen() && tabHasOutline({ path, fileKind })),
    slidePreview: { open: false, index: 0, mode: "preview" },
    readMode: false,
    fsWritable: true,
    styleToolbarOpen: null,
    syntaxHighlight: true,
    highlightTrailingWhitespace: false,
    codeBlocksCollapsed: false,
  };
  // A brand-new tab mounts its editor fresh, so `initialCaret` (seeded from
  // `caret`) lands the position with no imperative command needed, and the
  // editor opens with it in the middle of the view. landAtTop forces top,
  // overriding any restored position; an implicit open (a link, Search, a
  // reopen of a closed file) lands the file's remembered caret.
  if (opts.landAtTop) newTab.caret = { from: 0, to: 0 };
  else if (opts.initialSelection) newTab.caret = { ...opts.initialSelection };
  else {
    const saved = readCaret(path);
    if (saved) newTab.caret = saved;
  }
  tabs.push(newTab);
  placeCreatedTab(p, side, newTab.id, opts.focus);
  // Pull keyboard focus to the just-opened editor: making it the active tab
  // isn't enough on its own (the editor's focus effect only grabs the live
  // ref on a focus pulse, and the prior terminal keeps DOM focus).
  // This is the `cs open {path}` path too (handleWindowCommand -> openInPane).
  if (opts.focus !== false) bumpTabFocusPulse();
  const caretClaim = Symbol(newTab.id);
  openCaretClaims.set(newTab.id, caretClaim);
  await loadTabContent(newTab.id, path);
  // A deck moved from another window keeps the Outline it had there.
  if (opts.outlineOpen === undefined) maybeAutoOpenSlidesOutline(paneId, newTab.id);
  landAtTopAfterLoad(paneId, newTab.id, opts, caretClaim);
}

/// A freshly opened slides file auto-opens the Outline once. Slide-ness is
/// only knowable after the content loads (a `chan:` frontmatter block with
/// `kind: slides`, parsed client-side), and the Outline is where the slide
/// Preview / Present controls live, so a first open surfaces them.
///
/// Re-fetch the live tab by id: `loadTabContent` mutates the $state proxy
/// stored by `p.tabs.push`, not the pre-push `newTab` reference, whose
/// `content` is still "" after the await. This fires only on a first open
/// through `openInPane` that names no Outline (a tab moved from another
/// window names the one it had); session restore, reload-from-disk,
/// duplication, and refocus of an existing tab all bypass this spot, so a
/// user who closes the Outline (persisted as the `ol` bit) keeps it closed on
/// the next reload.
function maybeAutoOpenSlidesOutline(paneId: string, tabId: string): void {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return;
  const found = findTabInPane(node, tabId);
  const t = found?.tab.kind === "file" ? found.tab : undefined;
  if (!t || t.error || t.fileMissing || t.outlineOpen) return;
  if (parseSlidesSpec(t.content) === null) return;
  setTabOutlineOpen(t, true);
}

/// Once a fresh explicit top-open (landAtTop, e.g. `cs open <file>`) finishes
/// streaming, issue a caret command at the document start so the editor
/// re-claims focus once the content lands. An empty new file otherwise never
/// grabs focus: the editor's own caret-restore bails on a zero-length doc.
/// Nothing lands once a caret command was sent to the tab while the file read
/// (`openCaretClaims`), as another open of the tab at a selection sends one:
/// that request is newer than this open's.
///
/// Any other open set its caret at open time (an open-at-selection's, or the
/// file's remembered caret), so the editor mounts on it and opens with it in
/// the middle of the view. A command here would move a mounted editor's
/// caret and scroll it only as far as the edge of the view.
function landAtTopAfterLoad(
  paneId: string,
  tabId: string,
  opts: OpenFileOptions,
  claim: symbol,
): void {
  if (openCaretClaims.get(tabId) !== claim) return;
  openCaretClaims.delete(tabId);
  if (!opts.landAtTop) return;
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return;
  const found = findTabInPane(node, tabId);
  const t = found?.tab.kind === "file" ? found.tab : undefined;
  if (!t || t.error || t.fileMissing) return;
  issueCaretCommand(t, 0, 0);
}

export function openInActivePane(
  path: string,
  opts: OpenFileOptions = {},
): Promise<void> {
  return openInPane(layout.activePaneId, path, opts);
}

/// Resolve a wiki / markdown-link stem before opening, since the file read
/// route takes a path verbatim. Only a confirmed missing link falls back to
/// the raw target and its missing-file banner; other failures leave tabs alone.
export async function openLinkTarget(
  target: string,
  opts: OpenFileOptions = {},
): Promise<void> {
  let path = target;
  try {
    const res = await api.resolveLink(target);
    // A link to a directory opens the file browser at that folder rather
    // than the text editor (which would reject it as "not a text file").
    if (res.is_dir) {
      openBrowserInActivePane({ select: res.path });
      return;
    }
    path = res.path;
  } catch (e) {
    if (!(e instanceof ApiError && e.status === 404 && apiErrorCode(e) === "link_not_found")) {
      notify(errorText(e));
      return;
    }
  }
  await openInActivePane(path, opts);
}

/// Move the active pane's selection through side A's tabs followed by side
/// B's tabs. Previous wraps from side A's first tab to side B's last tab;
/// next wraps from side B's last tab to side A's first tab. A one-sided pane
/// therefore cycles within that side. If the visible side has no valid active
/// tab, next enters the first tab and previous enters the last tab in the
/// combined order.
///
/// Chord-driven tab switches need to also move keyboard focus to the
/// new active surface; otherwise the next keystroke lands in the prior
/// tab. Mouse-click tab switch already works because terminal tabs have
/// a `$effect` that fires on the `focused` prop flip, but some tab
/// kinds don't have an equivalent path and the chord-fired switch
/// leaves the previously-focused contenteditable holding OS focus until
/// something explicitly takes it.
///
/// Mechanism: a global $state counter bumped here. Tab-kind components
/// subscribe via $effect; when the pulse increments AND the tab is
/// focused, the component re-runs its focus routine in a microtask.
export const tabFocusPulse = $state({ value: 0 });
export function bumpTabFocusPulse(): void {
  tabFocusPulse.value += 1;
  // Blur the currently-focused element after bumping. The chord keydown
  // was synchronously dispatched while the prior tab's input had DOM
  // focus; even if the active tab changes, the prior element retains
  // `document.activeElement` until something explicitly takes focus.
  // Blurring parks focus on `<body>` so the new tab's pulse-triggered
  // focus call can land cleanly without racing the contenteditable.
  // SSR-safe; skips `<body>` so we don't blur the default focus owner.
  if (typeof document === "undefined") return;
  const el = document.activeElement;
  if (el instanceof HTMLElement && el !== document.body) {
    // A dialog, a survey or a cover holds the keyboard through its own
    // surface: a pulse fired while one is open leaves focus where it is
    // instead of dropping its field to the body. The covers (the screen
    // lock's PIN, the reconnect and session-ended cards) carry no owner tag,
    // so the dialog roles, not the tag, are what this reads. The command
    // deck's own input counts too: it is the surface holding the keyboard
    // while it is open.
    if (el.closest('[role="dialog"], [role="alertdialog"]')) return;
    el.blur();
  }
}

export function selectPrevTabInActivePane(): void {
  const p = activePane();
  const side = paneSide(p);
  const tabs = paneTabOrder(p);
  const activeId = paneActiveTabId(p, side);
  if (tabs.length === 0) return;
  const idx = tabs.findIndex((entry) => entry.side === side && entry.tab.id === activeId);
  const target =
    idx < 0 ? tabs[tabs.length - 1]! : tabs[(idx - 1 + tabs.length) % tabs.length]!;
  setPaneActiveTabId(p, target.tab.id, target.side);
  p.side = target.side;
  bumpTabFocusPulse();
}

export function selectNextTabInActivePane(): void {
  const p = activePane();
  const side = paneSide(p);
  const tabs = paneTabOrder(p);
  const activeId = paneActiveTabId(p, side);
  if (tabs.length === 0) return;
  const idx = tabs.findIndex((entry) => entry.side === side && entry.tab.id === activeId);
  const target = idx < 0 ? tabs[0]! : tabs[(idx + 1) % tabs.length]!;
  setPaneActiveTabId(p, target.tab.id, target.side);
  p.side = target.side;
  bumpTabFocusPulse();
}

/// Select the Nth tab in the active pane (0-indexed). Silent no-op
/// when the index is out of range, matching the browser behavior of
/// Cmd+9 jumping to the last tab only when nine or more exist.
export function selectTabAtIndexInActivePane(index: number): void {
  const p = activePane();
  const side = paneSide(p);
  const tabs = paneTabs(p, side);
  if (index < 0 || index >= tabs.length) return;
  setPaneActiveTabId(p, tabs[index].id, side);
  bumpTabFocusPulse();
}

function leafIdsInOrder(
  nodeId: string,
  out: string[] = [],
  state: LayoutState = activeLayout(),
): string[] {
  const n = state.nodes[nodeId];
  if (!n) return out;
  if (n.kind === "leaf") {
    out.push(n.id);
    return out;
  }
  leafIdsInOrder(n.a, out, state);
  leafIdsInOrder(n.b, out, state);
  return out;
}

export function selectPrevPane(): void {
  const current = activeLayout();
  const panes = leafIdsInOrder(current.rootId, [], current);
  if (panes.length < 2) return;
  const idx = panes.indexOf(current.activePaneId);
  if (idx < 0) return;
  current.activePaneId = panes[(idx - 1 + panes.length) % panes.length]!;
}

export function selectNextPane(): void {
  const current = activeLayout();
  const panes = leafIdsInOrder(current.rootId, [], current);
  if (panes.length < 2) return;
  const idx = panes.indexOf(current.activePaneId);
  if (idx < 0) return;
  current.activePaneId = panes[(idx + 1) % panes.length]!;
}

export function focusColorForWindow(): FocusColor {
  return layout.focusColor ?? "blue";
}

export function setWindowFocusColor(color: FocusColor): void {
  layout.focusColor = color;
  if (paneMode.draft) paneMode.draft.focusColor = color;
}

/// Locate a tab anywhere in the layout: the pane holding it, the side it sits
/// on, the mutable array it lives in and its index.
///
/// `closeTabAsync` and `dropTabsById` resolve through this AFTER their last
/// await. A close waits on a draft prompt, a close confirm and the terminal
/// close sink, and the layout is free to change while it waits: the user can
/// reorder a pane, drag the tab to the other side of a split or to another
/// pane, a peer's layout can arrive, a Hybrid Nav commit can replace every
/// node with a clone, and a second close can land. A pane object or an index
/// captured before those awaits then belongs to a tree nobody is looking at.
function locateTab(tabId: string): {
  paneId: string;
  pane: Pane;
  side: PaneSide;
  tabs: Tab[];
  index: number;
  tab: Tab;
} | null {
  for (const [paneId, node] of Object.entries(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (!found) continue;
    return {
      paneId,
      pane: node,
      side: found.side,
      tabs: found.tabs,
      index: found.index,
      tab: found.tab,
    };
  }
  return null;
}

/// The tab a close names, as the layout holds it, or null when pane `paneId`
/// does not show it.
///
/// A caller names the pane it draws the tab in, and Hybrid Nav draws the
/// draft: its panes place the layout's tabs elsewhere, some in panes the
/// layout lacks. A pane of the draft that shows the tab therefore names it as
/// the layout's own pane does, and the tab closed is the one the layout holds
/// under that id. A tab only the draft holds is not the layout's to close.
/// `side` asks for the tab on that side of the pane alone.
function tabNamedByClose(paneId: string, tabId: string, side?: PaneSide): Tab | null {
  const draft = paneMode.active ? paneMode.draft : null;
  const drawn = draft ? leafPaneFrom(draft, paneId) : null;
  if (drawn && findTabInPane(drawn, tabId, side)) return locateTab(tabId)?.tab ?? null;
  // A pane only the draft has holds nothing of the layout's.
  if (drawn && !leafPaneFrom(layout, paneId)) return null;
  return findTabInPane(pane(paneId), tabId, side)?.tab ?? null;
}

/// The tab pane `paneId` names as `tabId`, read as a close reads it
/// (`tabNamedByClose`), or null where no pane of the layout or of the draft
/// has that id. What follows a tab's drag to another window asks through
/// here: the drag began in a pane the window drew, and the save and the close
/// that let the tab go must find the tab that pane showed.
export function tabNamedInPane(paneId: string, tabId: string, side?: PaneSide): Tab | null {
  if (!leafPaneFrom(layout, paneId) && !leafPaneFrom(activeLayout(), paneId)) return null;
  return tabNamedByClose(paneId, tabId, side);
}

/// Remove `ids` from wherever each one sits now, and only from there.
///
/// Per id this does what the end of `closeTabAsync` does for its one tab:
/// resolve it where it is now, remember it against the pane and side it
/// ended on, splice it out and fix that side's active tab if it was the one
/// removed. It does not set that function's move-out flag for a cross-window
/// terminal drag. An id nobody holds any more was closed or discarded while
/// the prompt was open, so it is skipped rather than chased. Everything not in
/// the set is untouched, which is what leaves an arrival alone. It runs no
/// draft flow either, so a draft it closes keeps its file and is remembered
/// as kept.
///
/// A file tab's live session is left to its host's lingering release, so what
/// an editor commits as it is torn down still reaches the authority.
/// `detachSessions` releases each one before its tab goes instead, as a tab's
/// close does: a forced close commits nothing, and a session that lingered
/// would take the stroke a board hands over at its teardown.
function dropTabsById(ids: ReadonlySet<string>, detachSessions = false): void {
  const ended: string[] = [];
  for (const id of ids) {
    const found = locateTab(id);
    if (!found) continue;
    // Match closeTabOnce: detach before rememberClosedTab so teardown clears
    // any hold-only save gate while preserving a real unresolved-push claim
    // (preventing a competing classic PUT if reopened before a new session).
    if (found.tab.kind === "file" && detachSessions) {
      releaseDocSessionForTab(id, true);
    }
    rememberClosedTab(found.paneId, found.side, found.tab, draftFileStays(found.tab));
    if (found.tab.kind === "file") {
      endTabLoad(id);
    }
    found.tabs.splice(found.index, 1);
    if (paneActiveTabId(found.pane, found.side) === id) {
      setPaneActiveTabId(
        found.pane,
        found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
        found.side,
      );
    }
    if (found.tab.kind === "file") draftLetsGoOfClosedFileTab(id);
    if (found.tab.kind === "file") noteBufferEnded(id);
    if (found.tab.kind === "file") ended.push(found.tab.tabLifetimeId);
  }
  reapTabDocs(liveFileTabIds());
  for (const lifetime of ended) endClosedLifetime(lifetime);
}

/// Ends the recovery lifetime of a file tab the layout no longer holds, in the step that removed it: its locks go and its copy ids stop reading as this page's before anything else runs, so a reopen in the same turn can recover what it kept. A lifetime another tab of the layout still carries goes on.
function endClosedLifetime(lifetime: string): void {
  if (!untrack(() => openFileTabs()).some((t) => t.tabLifetimeId === lifetime)) endTabLifetime(lifetime);
}

/// The ids of the file tabs the layout holds: a tab's hub lives exactly as
/// long as its id is one of them.
function liveFileTabIds(): Set<string> {
  const ids = new Set<string>();
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) if (t.kind === "file") ids.add(t.id);
  }
  return ids;
}

// ---- a close of tabs or panes under the close controller ----------------
//
// A close of tabs or panes the person starts runs as one operation of the
// page's close controller (`closePreflight.svelte.ts`). It takes the slot at
// the gesture and holds its targets' classic writes; drains within the
// controller's budget (the editors' input read and stored, each tab's
// pending edits sent, the sessions waited on), with its one save attempt;
// then collects every decision (questions, the draft dialog, a read of the
// draft) with no budget and nothing irreversible. Just before its first
// step that cannot be undone it takes ownership with the capture check over
// its targets only, so an editor in a pane that stays keeps taking input.
// Each later step re-checks against the consent, counting what this close
// itself already removed, and the discard of the departing tabs' copies and
// their removal are one synchronous step. A step that finds the page moved
// stops there, says what already happened, and the page goes on as it was.

type CloseController = typeof import("./closePreflight.svelte");
type CloseReadingModule = typeof import("./closeState.svelte");

/// A close of tabs or panes holding the page's close slot.
interface OwnedClose {
  readonly cp: CloseController;
  readonly state: CloseReadingModule;
  readonly close: LocalClose;
  /// The file tab lifetimes it closes.
  readonly lifetimes: readonly string[];
  /// When its drain's waits end: the gesture plus the controller's budget.
  readonly deadline: number;
  /// What it did that cannot be undone, as it happened, for the line that
  /// reports a close that stopped halfway.
  readonly done: string[];
  /// The shell of each terminal it closes, by tab id, as its decision read
  /// it (`terminalCloseIdentity`): a tab that runs another shell by the time
  /// its step comes is not the one decided about.
  readonly shells: Map<string, Shell>;
}

/// What the status line says of a close refused because another close holds
/// the page.
const CLOSE_BUSY = "Another close is in progress; close again once it ends.";

/// What a close's question adds while a save of one of its tabs still runs
/// past the drain.
const SAVE_STILL_RUNNING = "A save is still running and may still complete.";

/// What a close's question adds when an editor held input it could not read
/// at the moment the close was to go ahead.
const INPUT_UNREAD = "Your latest input could not be read in time and will be lost.";

function fileLifetimes(tabs: readonly Tab[]): string[] {
  return tabs.flatMap((t) => (t.kind === "file" ? [t.tabLifetimeId] : []));
}

/// The controller and the reading, once a close loaded them.
let closeModules: readonly [CloseController, CloseReadingModule] | null = null;

/// Start a close of `tabs` in `panes`: the slot taken and the targets'
/// classic writes held. Null, with the status line saying so, while another
/// close holds the page (its slot, or a barrier it raised). `receivedAt` is
/// when the page took the request for the close, the call itself unless the
/// caller names an earlier time: the drain's budget runs from it, whatever
/// loading the controller takes.
async function takeClose(panes: readonly string[], tabs: readonly Tab[], receivedAt = Date.now()): Promise<OwnedClose | null> {
  const lifetimes = fileLifetimes(tabs);
  closeModules ??= await Promise.all([import("./closePreflight.svelte"), import("./closeState.svelte")]);
  const [cp, state] = closeModules;
  const close = closeBarrierOp() === null ? cp.beginLocalClose(lifetimes, panes, receivedAt) : null;
  if (close === null) {
    notify(CLOSE_BUSY);
    return null;
  }
  holdClassicWrites(close.opId, lifetimes);
  return { cp, state, close, lifetimes, deadline: receivedAt + cp.LOCAL_DRAIN_MS, done: [], shells: new Map() };
}

/// End `owned`. `removed`: its tabs went, so the barrier lowers for every
/// editor that stays and only the departing tabs' fences lift. `restored`:
/// the page goes on as it was, with every copy stored again. Either way the
/// targets' classic writes are let go, and a target that stays with a change
/// to save is autosaved again.
function endClose(owned: OwnedClose, outcome: "removed" | "restored"): void {
  owned.cp.finishLocalClose(owned.close, outcome);
  releaseClassicWrites(owned.close.opId);
}

/// The tab the layout holds for `tab`'s id, as long as it is the tab a close
/// named: one of the same kind, a file tab of the same life (one reopened
/// under the same id is another), and, where `shells` names the shell the
/// close's decision read for a terminal, a terminal that runs no other. A
/// shell that ended since, by itself or by this close, is no other shell:
/// nothing of it is left that the decision did not cover.
function liveTarget(tab: Tab, shells?: ReadonlyMap<string, Shell>): Tab | null {
  const found = locateTab(tab.id)?.tab ?? null;
  if (found === null || found.kind !== tab.kind) return null;
  if (found.kind === "file" && found.tabLifetimeId !== (tab as FileTab).tabLifetimeId) return null;
  if (found.kind === "terminal" && isLiveTerminal(found)) {
    const shell = shells?.get(tab.id);
    if (shell !== undefined && !sameShell(shell, terminalCloseIdentity(found))) return null;
  }
  return found;
}

/// A terminal tab's shell as a close names it: its session and that
/// session's generation (`terminalCloseIdentity`).
type Shell = readonly [string | undefined, number | undefined];

/// Whether `now` is the shell a close read as `then`: the same session, at
/// the same generation where the close read one. A generation first heard
/// since, as a session's answer that comes while the close asks brings one,
/// is that session's own and no other shell.
function sameShell(then: Shell, now: Shell): boolean {
  return then[0] === now[0] && (then[1] === undefined || then[1] === now[1]);
}

/// Note for `owned` the shell each terminal of `tabs` runs now, as its
/// decision is taken.
function noteShells(owned: OwnedClose, tabs: readonly Tab[]): void {
  for (const tab of tabs) if (tab.kind === "terminal") owned.shells.set(tab.id, terminalCloseIdentity(tab));
}

/// What a close's line calls `tab`.
function closeName(tab: Tab): string {
  return tab.kind === "file" ? tabLabel(tab) : tab.kind === "terminal" ? terminalTabName(tab) : tab.title;
}

/// Whether a close's step taken without the person (the empty-file delete,
/// a new draft's discard, a stale answer's retry) waits: a save of the tab
/// runs, or its editor holds input it could not read.
function automationHeld(t: FileTab): boolean {
  return untrack(() => savingTabs.has(t.tabLifetimeId) || newDraftSaves.has(t.tabLifetimeId)) || inputUncaptured(t.tabLifetimeId);
}

/// Whether the close tries its one save of `t`: a tab holding unsaved text, not loading, with no save running (that one is observed instead), whose text the classic path writes. A tab a pump or a live session owns takes none: its text reaches the file through that writer alone, which the close's drain sends to and waits on, and a save would wait on its flush past the answer the drain ends at. A draft's tab is saved only where its draft flow would save it: its draft is there, and it holds text a save can write (not blank, and a drawing that parses).
function savesOnClose(t: FileTab): boolean {
  if (t.loading || !isDirty(t)) return false;
  if (untrack(() => savingTabs.has(t.tabLifetimeId))) return false;
  if (pumpedLoad(t) || liveSessionOwnsSaves(t)) return false;
  if (!isDraftTab(t)) return true;
  if (t.fileMissing || t.content.trim().length === 0) return false;
  return !isExcalidraw(t.path) || validateJsonBuffer(t.content) === null;
}

/// Wait until every one of `waits` settled or `deadline` passed.
function settledBy(waits: readonly Promise<unknown>[], deadline: number): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  return Promise.race([
    Promise.allSettled(waits).then(() => {}),
    new Promise<void>((resolve) => {
      timer = setTimeout(resolve, Math.max(0, deadline - Date.now()));
    }),
  ]).finally(() => clearTimeout(timer));
}

/// The close's drain, with its one save of each target that has unsaved
/// text (`savesOnClose`; none with `save` false) and the wait on a save
/// already running, all within the drain's budget; then the reading of the
/// targets as they are.
/// The save's outcome is read from the tab, never from the save's answer.
/// Null once the close is no longer the page's (a host request took over),
/// also when it was taken while the close waited on a save.
async function drainClose(owned: OwnedClose, tabs: readonly Tab[], save = true): Promise<CloseReading | null> {
  // The drain reads the editors' input and sends it before its first wait,
  // so a save started below writes what the editors held.
  const drained = owned.cp.drainLocalClose(owned.close);
  const waits: Promise<unknown>[] = [];
  for (const tab of tabs) {
    if (tab.kind !== "file") continue;
    const live = tabOfLife(tab);
    if (live === null) continue;
    // A save still with the tab's live session is not waited on: the drain
    // above sent to that session and waits on it.
    const running = untrack(() => writesOut(live.tabLifetimeId));
    if (running.length > 0) {
      waits.push(...running);
    } else if (save && savesOnClose(live) && owned.cp.ownsLocalTarget(owned.close, tab.tabLifetimeId)) {
      waits.push(
        performSave(live, owned.close.opId).catch((e: unknown) => {
          const now = tabOfLife(live);
          if (now !== null) sayClassicSaveFailure(now, e);
        }),
      );
    }
  }
  // A save already running is left to finish while the drain waits on it (`drainWaitsOnSaves`).
  if (waits.length > 0) await drainWaitsOnSaves(owned.close.opId, settledBy(waits, owned.deadline));
  if ((await drained) === null) return null;
  // The drain can answer before a save it did not wait on ends, and a host
  // request that comes in between takes the page from this close. The drain
  // is asked again once the saves ended: it answers only for a close the
  // page still holds, so one that was displaced asks the person nothing.
  if (waits.length > 0 && (await owned.cp.drainLocalClose(owned.close)) === null) return null;
  return owned.state.readClose({ kind: "lifetimes", lifetimes: owned.lifetimes });
}

/// Take ownership just before the first step that cannot be undone: the
/// capture check over the close's targets. Input an editor could not read,
/// or a page that moved since the consent, asks again (`decide`, with the
/// sentence the question must carry); true once the check holds.
async function admitClose(owned: OwnedClose, decide: (extra: string | null) => Promise<boolean>): Promise<boolean> {
  for (;;) {
    const check = owned.cp.checkLocalClose(owned.close, { needStored: false });
    if (check.kind === "ok") return true;
    if (check.kind === "gone") return false;
    if (!(await decide(check.kind === "input" ? INPUT_UNREAD : null))) return false;
  }
}

/// A close's decision, read as it is taken: `read` gives the reading of the
/// targets now and is called right before each question, so the consent is
/// what the last question showed; with no question asked, the consent is the
/// reading once the decision is taken.
function consentReader(owned: OwnedClose): { read: () => CloseReading; consent: () => CloseReading } {
  let basis: CloseReading | null = null;
  const now = () => owned.state.readClose({ kind: "lifetimes", lifetimes: owned.lifetimes });
  return {
    read: () => (basis = now()),
    consent: () => basis ?? now(),
  };
}

/// The check before a later step: the close is still the page's, the input
/// read, and nothing moved since the consent but what this close itself did
/// to the lifetimes of `projected`.
function stepStands(owned: OwnedClose, projected?: ReadonlySet<string>): boolean {
  return owned.cp.checkLocalClose(owned.close, { needStored: false, departed: projected }).kind === "ok";
}

/// The discard of the departing file tabs' recovery copies and their
/// removal, in one synchronous step: the copies go under the close's own
/// operation, all or none, then `remove` runs. False, with nothing removed,
/// when the discard did not go through. A tab whose life the registry never
/// started has no copy, and a page whose controller has not started has no
/// operation to discard under: their copies stay, as a forced close leaves
/// them.
function discardAndRemove(owned: OwnedClose, departing: readonly Tab[], remove: () => void): boolean {
  const lifetimes = fileLifetimes(departing).filter((l) => copyFieldsOf(l).copyId !== null);
  if (lifetimes.length > 0 && owned.cp.closeDocumentId() !== null) {
    const commit = owned.cp.discardLocalCopies(owned.close, lifetimes);
    if (commit.aborted !== null || commit.results.some((r) => r.status !== "success")) return false;
  }
  remove();
  return true;
}

/// Say where a close stopped: what it already did, then `rest`.
function reportStopped(owned: OwnedClose, rest: string): void {
  notify(owned.done.length === 0 ? `Close stopped: ${rest}` : `${owned.done.join("; ")}; ${rest}`);
}

/// Ask about the tabs of `tabs` the close holds at risk in `reading`, and
/// the live terminals among them: true when there is nothing to ask, or the
/// person closes anyway. Every tab at risk is named: a tab whose save left
/// it unsaved by its reason, a missing or possibly missing file's tab by
/// that, and any other (edits a live session has not confirmed, a save that
/// still runs, input not read) as holding edits not confirmed saved. `extra`
/// is a sentence the question must carry, which asks even when nothing else
/// would.
async function askBeforeClose(tabs: readonly Tab[], reading: CloseReading, extra: string | null): Promise<boolean> {
  const atRisk = new Set(reading.atRisk);
  const refused: FileTab[] = [];
  const onlyCopy: FileTab[] = [];
  const unchecked: FileTab[] = [];
  const unconfirmed: FileTab[] = [];
  let saveRunning = false;
  for (const tab of tabs) {
    if (tab.kind !== "file") continue;
    const live = liveFileTabById(tab.id) ?? tab;
    if (!atRisk.has(live.tabLifetimeId)) continue;
    if (untrack(() => saveMayComplete(live.tabLifetimeId))) saveRunning = true;
    if (holdsUnsavedText(live) && (live.loading || live.saveError || live.fileMissing)) refused.push(live);
    else if (holdsMissingFileText(live) || holdsGoneDraftText(live)) onlyCopy.push(live);
    else if (holdsUncheckedFileText(live)) unchecked.push(live);
    else unconfirmed.push(live);
  }
  const lost = [
    ...(refused.length > 0 ? [notSavedSentence(refused)] : []),
    ...(onlyCopy.length > 0 ? [onlyCopySentence(onlyCopy)] : []),
    ...(unchecked.length > 0 ? [uncheckedSentence(unchecked)] : []),
    ...(unconfirmed.length > 0 ? [unconfirmedSentence(unconfirmed)] : []),
    ...(saveRunning ? [SAVE_STILL_RUNNING] : []),
    ...(extra !== null ? [extra] : []),
  ];
  const terminals = tabs.filter((t) => closeRisk(t) === "live-terminal");
  if (terminals.length === 0 && lost.length === 0) return true;
  const parts: string[] = [];
  if (terminals.length > 0) {
    parts.push(
      terminals.length === 1
        ? `${terminalTabName(terminals[0] as TerminalTab)} is still running`
        : `${terminals.length} live terminals are still running`,
    );
  }
  if (lost.length > 0 && parts.length > 0) {
    // Two kinds of thing end here, so the title and the buttons name
    // neither; the message says both.
    return uiConfirm({
      title: "Close tabs?",
      message: [...lost, ...parts.map((part) => `${part}.`)].join(" "),
      confirmLabel: "Close",
      destructive: true,
    });
  }
  if (lost.length > 0) return confirmCloseLosing(lost.join(" "));
  return uiConfirm({
    title: "Close tab?",
    message: `${parts.join(" and ")}. Close anyway?`,
    confirmLabel: "Close",
    destructive: false,
  });
}

/// What a close tells the user of the tabs holding edits that are not
/// confirmed saved.
function unconfirmedSentence(tabs: FileTab[]): string {
  if (tabs.length === 1) {
    return `${tabLabel(tabs[0]!)} holds edits that are not confirmed saved. They will be lost.`;
  }
  const names = tabs.map((t) => tabLabel(t));
  const last = names.pop()!;
  return `${tabs.length} files hold edits that are not confirmed saved: ${names.join(", ")} and ${last}. Their changes will be lost.`;
}

/// The close of the tabs `closing` of a pane under the close's slot: the
/// drain with the close's one save of each, one question for all of them,
/// the capture check, each live shell's close re-checked, and last the
/// discard of the file tabs' copies with `remove` in one synchronous step.
/// True once they went.
///
/// The decision is about the tabs as it read them. An id that names another
/// tab by the time its step comes (a file closed and opened again under it,
/// a terminal running another shell) was no part of it: that tab is asked
/// nothing, loses nothing and stays, `remove` is handed only the ids that
/// still name the tabs decided about, read in the step that removes them,
/// and the close answers false with a line naming what stayed.
async function closeTabsOwned(owned: OwnedClose, closing: readonly Tab[], remove: (ids: ReadonlySet<string>) => void): Promise<boolean> {
  if (closing.some(isDraftTab)) {
    notify("Close Drafts individually to save or discard them");
    return false;
  }
  if ((await drainClose(owned, closing)) === null) return false;
  const decide = async (extra: string | null): Promise<boolean> => {
    const targets = closing.flatMap((t) => liveTarget(t) ?? []);
    noteShells(owned, targets);
    const reader = consentReader(owned);
    if (!(await askBeforeClose(targets, reader.read(), extra))) return false;
    return owned.cp.recordLocalConsent(owned.close, reader.consent()) !== null;
  };
  if (!(await decide(null))) return false;
  if (!(await admitClose(owned, decide))) return false;
  for (const tab of closing) {
    if (tab.kind !== "terminal") continue;
    const live = liveTarget(tab, owned.shells);
    if (live === null || live.kind !== "terminal") continue;
    if (!stepStands(owned)) {
      reportStopped(owned, "the other tabs changed and stayed open.");
      return false;
    }
    if (!(await runTerminalCloseSink(live))) {
      reportStopped(owned, `${terminalTabName(live)} did not close, so the other tabs stayed open.`);
      return false;
    }
    owned.done.push(`${terminalTabName(live)} closed`);
  }
  if (!stepStands(owned)) {
    reportStopped(owned, "the other tabs changed and stayed open.");
    return false;
  }
  const departing = closing.flatMap((t) => liveTarget(t, owned.shells) ?? []);
  if (!discardAndRemove(owned, departing, () => remove(new Set(departing.map((t) => t.id))))) {
    reportStopped(owned, "their recovery copies could not be removed, so the tabs stayed open.");
    return false;
  }
  // What the ids still name once the tabs decided about went.
  const others = closing.flatMap((t) => locateTab(t.id)?.tab ?? []);
  if (others.length > 0) {
    reportStopped(owned, `${others.map(closeName).join(", ")} changed while the close decided and stayed open.`);
    return false;
  }
  return true;
}

export function closeTab(
  paneId: string,
  tabId: string,
  opts?: CloseTabOptions,
): Promise<void> {
  return closeTabAsync(paneId, tabId, opts);
}

/// Tabs whose close is in flight.
///
/// A close awaits a draft prompt, a confirm and the terminal close sink before
/// it removes anything, and a second close raised for the same tab inside that
/// window would run the sink again. The WS close frame survives that, since
/// `explicitCloseSession` is guarded by the session id the first call clears,
/// but the Rich Prompt draft discard beside it is not: it would issue a second
/// delete for a folder that is already going, fire and forget with no catch on
/// either call. One close per tab at a time instead.
const closingTabIds = new Set<string>();

async function closeTabAsync(
  paneId: string,
  tabId: string,
  opts?: CloseTabOptions,
): Promise<void> {
  if (closingTabIds.has(tabId)) return;
  if (closeBarrierRefuses(paneTouch([paneId], [tabNamedByClose(paneId, tabId)]), opts?.byOp)) return;
  closingTabIds.add(tabId);
  try {
    await closeTabOnce(paneId, tabId, opts);
  } finally {
    closingTabIds.delete(tabId);
  }
}

async function closeTabOnce(
  paneId: string,
  tabId: string,
  opts?: CloseTabOptions,
): Promise<void> {
  const tab = tabNamedByClose(paneId, tabId);
  if (!tab) return;
  // A forced close asks nothing and decides nothing, a step of the close
  // that holds the page (`byOp`) runs under that close, and a tab that holds
  // no text and runs no shell has nothing to decide: none takes the close's
  // slot.
  if (opts?.force || opts?.byOp !== undefined || (tab.kind !== "file" && tab.kind !== "terminal")) {
    await closeTabUnowned(tab, opts);
    return;
  }
  const owned = await takeClose([paneId], [tab]);
  if (owned === null) return;
  let outcome: "removed" | "restored" = "restored";
  try {
    if (await closeTabOwned(owned, tab)) outcome = "removed";
  } finally {
    endClose(owned, outcome);
  }
}

/// What a close of one tab knows of it before its steps run: whether a
/// cross-window move takes its terminal, which session that moves, whether
/// its file was deleted with it, whether a draft's file stays, and what the
/// caller of a forced close knows of the file.
type ClosedTabNote = {
  movingOut: boolean;
  movedSession: string | null;
  discarded: boolean;
  keptDraft: boolean;
  file?: "gone" | "moved";
};

/// Read before the terminal close-sink consumes `terminalsMovingOut`. A
/// cross-window MOVE marks the tab moving-out (Pane.svelte drag-end) right
/// before its close. The session id is read with it because on a move the
/// sink (TerminalTab's `closeTerminalForTab`) clears the tab's session
/// binding before the reopen record is built.
function noteMoveOut(tab: Tab): Pick<ClosedTabNote, "movingOut" | "movedSession"> {
  return {
    movingOut: tab.kind === "terminal" && terminalsMovingOut.has(tab.id),
    movedSession: tab.kind === "terminal" ? (tab.terminalSessionId ?? null) : null,
  };
}

/// A close that takes no slot: a forced one, which runs no draft flow and
/// asks nothing, so a draft's file is where it was unless the caller says
/// the path was deleted, or the close of a tab with no text and no shell.
async function closeTabUnowned(tab: Tab, opts?: CloseTabOptions): Promise<void> {
  const move = noteMoveOut(tab);
  const keptDraft = opts?.force === true && draftFileStays(tab) && opts.file !== "gone";
  if (tab.kind === "terminal" && !(await runTerminalCloseSink(tab))) return;
  spliceClosedTab(tab.id, { ...move, discarded: false, keptDraft, file: opts?.file });
}

/// Remove the closed tab from wherever the layout holds it now, and keep
/// what reopens it. False when no pane holds it any more: someone else closed
/// it while the close waited, so there is nothing left to do.
function spliceClosedTab(tabId: string, note: ClosedTabNote): boolean {
  const now = locateTab(tabId);
  if (!now) return false;
  // Record the close's moved terminal for the empty-window discard guard. Set
  // unconditionally (null for a real close) so a prior move-out can't leak into
  // a later genuine discard, and set right before the splice so the reactive
  // empty-window `$effect` reads it deterministically.
  lastMovedOut = note.movingOut && now.tab.kind === "terminal" ? { session: note.movedSession } : null;
  // A discarded file has nothing to reopen: the close deleted it, and every
  // claim the record would carry about disk (`saved`, the mtime token, the
  // authority version, `openedEmpty`) belongs to a load that ended. Replaying
  // one onto a path something else has since recreated is how a later close
  // deletes a file this tab never read. A draft that moved to another window
  // was not closed: that window holds it now.
  const movedDraft = note.file === "moved" && isDraftTab(now.tab);
  // Close releases the tab's live session at once (no remount linger): the close's drain sent and waited on what the editor held, and the immediate detach asks the server for a prompt flush of anything residual. Release before recording the closed tab so a hold-only save gate cleared by teardown does not leak into the reopen record, while a forced close with an in-flight push still records its real unresolved-push claim so a reopened tab withholds classic PUT until a new session reconciles it (endTabLoad still runs after rememberClosedTab so readFailed is captured).
  if (now.tab.kind === "file") {
    releaseDocSessionForTab(tabId, true);
  }
  if (!note.discarded && !movedDraft) rememberClosedTab(now.paneId, now.side, now.tab, note.keptDraft);
  if (now.tab.kind === "file") {
    // Past every prompt, so a close the user cancelled or a draft flow that
    // refused has already returned and left its load running.
    endTabLoad(tabId);
  }
  now.tabs.splice(now.index, 1);
  if (paneActiveTabId(now.pane, now.side) === tabId) {
    setPaneActiveTabId(
      now.pane,
      now.tabs[Math.max(0, now.index - 1)]?.id ?? null,
      now.side,
    );
  }
  if (now.tab.kind === "file") draftLetsGoOfClosedFileTab(tabId);
  if (now.tab.kind === "file") noteBufferEnded(tabId);
  reapTabDocs(liveFileTabIds());
  if (now.tab.kind === "file") endClosedLifetime(now.tab.tabLifetimeId);
  // Do NOT auto-collapse an empty Hybrid pane. Closing the last tab
  // should leave the pane in place rendering the empty landing so the
  // Hybrid structure survives a transient empty state. Use the explicit
  // `closePane` action to dismiss the pane.
  return true;
}

/// What a close of one tab does once the person decided: remove it as it
/// is, remove a draft's tab whose file stays, discard or promote the draft
/// first, delete the empty file first, or nothing (Keep editing).
type TabClosePlan =
  | { kind: "keep" }
  | { kind: "plain" }
  | { kind: "kept-draft" }
  | { kind: "draft-discard" }
  | { kind: "draft-promote"; target: string }
  | { kind: "empty-file" };

/// The close of one file or terminal tab under the close's slot: the drain
/// (with the close's one save), the decision with its questions, the capture
/// check that takes ownership, then the steps that cannot be undone, each
/// re-checked, and last the discard of its copies and its removal in one
/// synchronous step. True once the tab went.
async function closeTabOwned(owned: OwnedClose, tab: Tab): Promise<boolean> {
  const move = noteMoveOut(tab);
  // Whether a draft's file stays is read at the gesture: the close's own
  // save can make a draft's tab read as its file, which would skip the
  // dialog the person's typing calls for.
  const keepsDraftFile = isDraftTab(tab) && closeKeepsDraftFile(tab);
  if ((await drainClose(owned, [tab])) === null) return false;
  // Set by `decide`, which the capture check can run again.
  let plan = { kind: "keep" } as TabClosePlan;
  const decide = async (extra: string | null): Promise<boolean> => {
    const live = liveTarget(tab);
    if (live === null) return false;
    noteShells(owned, [live]);
    const reader = consentReader(owned);
    plan = await planTabClose(live, reader.read, extra, keepsDraftFile);
    if (plan.kind === "keep") return false;
    return owned.cp.recordLocalConsent(owned.close, reader.consent()) !== null;
  };
  if (!(await decide(null))) return false;
  if (!(await admitClose(owned, decide))) return false;
  const live = liveTarget(tab, owned.shells);
  if (live === null) return false;
  const departing = new Set(fileLifetimes([live]));
  let discarded = false;
  const keptDraft = plan.kind === "kept-draft";
  if (live.kind === "terminal") {
    if (!(await runTerminalCloseSink(live))) return false;
    owned.done.push(`${terminalTabName(live)} closed`);
  } else if (plan.kind === "draft-discard" || plan.kind === "draft-promote") {
    // A draft step that fails says why itself, and nothing ran before it.
    if ((await runDraftPlan(live as FileTab, plan)) === "failed") return false;
    owned.done.push(plan.kind === "draft-discard" ? "The draft was discarded" : "The draft was saved");
  } else if (plan.kind === "empty-file") {
    const result = await discardEmptyFileOnClose(live as FileTab);
    discarded = result === "deleted";
    if (discarded) owned.done.push("The empty file was deleted");
  }
  // What this close did to the tab (its draft or its file gone) is its own
  // work: the check compares everything else.
  const projected = owned.done.length > 0 ? departing : undefined;
  if (liveTarget(tab, owned.shells) === null || !stepStands(owned, projected)) {
    reportStopped(owned, "the tab changed and stayed open.");
    return false;
  }
  const note: ClosedTabNote = { ...move, discarded, keptDraft };
  if (!discardAndRemove(owned, [live], () => void spliceClosedTab(live.id, note))) {
    reportStopped(owned, "its recovery copy could not be removed, so the tab stayed open.");
    return false;
  }
  return true;
}

/// The decision of one tab's close, with its questions. A draft runs its
/// own flow; an empty file the tab opened empty is deleted unasked, unless a
/// save of it runs or its editor holds input it could not read; any other
/// tab is asked about when it is at risk or runs a live shell.
async function planTabClose(
  tab: Tab,
  read: () => CloseReading,
  extra: string | null,
  keepsDraftFile: boolean,
): Promise<TabClosePlan> {
  if (isDraftTab(tab)) {
    if (keepsDraftFile) {
      // The draft's file stays, so the draft flow has nothing to decide. A
      // load reading over text the tab has not saved holds that text until
      // its install, and a save over a load writes nothing: the close asks
      // as it does of any loading tab that holds unsaved text.
      return (await askBeforeClose([tab], read(), extra)) ? { kind: "kept-draft" } : { kind: "keep" };
    }
    return planDraftClose(tab, read, extra);
  }
  if (extra === null && shouldDiscardEmptyFileOnClose(tab) && !automationHeld(tab)) {
    // Asking nothing is deliberate: the tab is clean and empty, and its
    // removal below deletes the file it opened empty.
    return { kind: "empty-file" };
  }
  return (await askBeforeClose([tab], read(), extra)) ? { kind: "plain" } : { kind: "keep" };
}

/// Closes the tab of a pumped load whose file is gone, keeping its text on this device: the missing file's Close. A plan of its own for this one tab under the close's slot: the drain (no save, since the file is gone), the consent the person gave by pressing Close, and the capture check that needs the tab's copy proved now under a Keep policy that offers it (`needStored`), immediately before the splice. The tab must still be the same missing file of the same life, load and pump. Its copy is not discarded: the splice gives up the hub, the pump and the lifetime's names in the step that removes the tab, so a reopen of the path in this window finds the copy free to recover. Unread input, a Keep policy that withholds Keep, a copy that cannot be proved or a tab that moved keeps the tab open, with the reason on the status line. "closed" once the tab went.
export async function closeMissingReplicaTab(paneId: string, tabId: string): Promise<"closed" | "kept"> {
  const tab = tabNamedByClose(paneId, tabId);
  if (tab === null || tab.kind !== "file" || !untrack(() => replicaFileMissing(tab)) || closingTabIds.has(tabId)) return "kept";
  if (closeBarrierRefuses(paneTouch([paneId], [tab]))) return "kept";
  closingTabIds.add(tabId);
  try {
    const owned = await takeClose([paneId], [tab]);
    if (owned === null) return "kept";
    let outcome: "removed" | "restored" = "restored";
    try {
      if (await keepMissingOwned(owned, tab)) outcome = "removed";
    } finally {
      endClose(owned, outcome);
    }
    return outcome === "removed" ? "closed" : "kept";
  } finally {
    closingTabIds.delete(tabId);
  }
}

/// The steps of `closeMissingReplicaTab` under the close's slot; true once the tab went.
async function keepMissingOwned(owned: OwnedClose, tab: FileTab): Promise<boolean> {
  const move = noteMoveOut(tab);
  const binding = untrack(() => pumpBindingOf(tab));
  const loads = tabLoadVersions.get(tab.id);
  // Where the tab is as its close begins, and the renames it has followed: a pump stays bound to the path its load read, which a tab that followed a move since has left, so the binding's path says nothing of whether the tab moved during the close.
  const path = tab.path;
  const renames = renamesFollowed(tab.id);
  // The same missing file of the same life, load and pump the person pressed Close on: at the same path, with no rename followed since (a tab renamed away and back is at the file the second rename moved there).
  const sameTarget = (): FileTab | null => {
    const live = liveTarget(tab);
    if (live === null || live.kind !== "file" || binding === null) return null;
    const stands = live.path === path && renamesFollowed(live.id) === renames && tabLoadVersions.get(live.id) === loads &&
      pumpBindingOf(live) === binding && untrack(() => replicaFileMissing(live));
    return stands ? live : null;
  };
  const reading = await drainClose(owned, [tab], false);
  if (reading === null) return false;
  if (sameTarget() === null) {
    reportStopped(owned, "the tab changed and stayed open.");
    return false;
  }
  if (owned.cp.recordLocalConsent(owned.close, owned.state.readClose({ kind: "lifetimes", lifetimes: owned.lifetimes })) === null) return false;
  const check = owned.cp.checkLocalClose(owned.close, { needStored: true });
  switch (check.kind) {
    case "gone":
      return false;
    case "input":
      reportStopped(owned, "its editor held input that could not be read, so the tab stayed open.");
      return false;
    case "policy":
      reportStopped(owned, "keeping its text on this device is not available here, so the tab stayed open.");
      return false;
    case "storage":
      reportStopped(owned, `its text could not be kept on this device, so the tab stayed open. ${COPY_FAILURE_SENTENCES[check.failure]}`);
      return false;
    case "moved":
      reportStopped(owned, "the tab changed and stayed open.");
      return false;
  }
  const live = sameTarget();
  if (live === null) {
    reportStopped(owned, "the tab changed and stayed open.");
    return false;
  }
  // No discard: the proved copy is what the person keeps.
  return spliceClosedTab(live.id, { ...move, discarded: false, keptDraft: false });
}

/// Remove a terminal tab whose session was EXPLICITLY closed server-side
/// (the user / another window / `cs terminal close` deleted it -- the
/// `closed{reason:"explicit"}` frame in TerminalTab.svelte). Unlike
/// `closeTab`, this skips the confirm prompt and the WS close sink: the
/// session is already gone, so there is nothing to confirm or to tell the
/// server. Drops the dead tab from its pane with the same active-tab /
/// empty-pane bookkeeping as `closeTab` (no pane auto-collapse, not added to
/// the reopen-closed list -- the session can't be reattached). Under Option A
/// a terminal-only window is ephemeral, so once the dead tab is gone the
/// debounced session save deletes the window's blob if no durable content
/// remains. No-op if the tab is no longer in the layout.
export function removeExplicitlyClosedTerminalTab(tabId: string): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (!found) continue;
    found.tabs.splice(found.index, 1);
    if (paneActiveTabId(node, found.side) === tabId) {
      setPaneActiveTabId(
        node,
        found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
        found.side,
      );
    }
    return;
  }
}

/// Server-side seed for a brand-new draft (see
/// `crates/chan-server/src/routes/drafts.rs::NEW_DRAFT_CONTENT`).
/// A draft whose buffer matches this string and is clean against disk
/// has not been edited since creation. Treat it as empty so the close
/// path skips the "Close Draft" modal for pristine drafts.
const NEW_DRAFT_SEED = "# Draft\n";

/// Server-side seed for a brand-new diagram (see
/// `crates/chan-server/src/routes/drafts.rs::NEW_DIAGRAM_CONTENT`). A
/// diagram whose buffer still matches this and is clean has not been
/// drawn on; discard it on close like a pristine markdown draft. Fires
/// only when the canvas leaves the buffer byte-identical to the seed on
/// mount; if it re-serializes to an equivalent-but-different form the
/// check simply does not match and the normal close path runs.
const NEW_DIAGRAM_SEED =
  '{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}';

/// Whether a draft's close leaves its file as it is: its load is running, or
/// its last read failed and nothing has been typed over what arrived. Either
/// way the buffer is not known to be the file (a load's tab holds what it
/// held before the read, or nothing on a first open), so an empty buffer is
/// not an empty draft, and a discard or a promote decided from it would act
/// on text the user has not seen. A loading tab is never dirty, and its
/// editor is read-only; one that holds unsaved text is asked about by the
/// close. A failed read's tab takes typing only once a sibling's save has
/// replaced its buffer, and the ordinary close saves that typing.
function closeKeepsDraftFile(tab: FileTab): boolean {
  return tab.loading || (tabLoadFailures.has(tab.id) && !holdsUnsavedText(tab));
}

/// Whether a close that runs no draft flow leaves a draft's file behind
/// `tab`: it does unless the file was already found missing.
function draftFileStays(tab: Tab): boolean {
  return isDraftTab(tab) && !tab.fileMissing;
}

/// Whether a draft's tab holds text that is not a new draft's: some text
/// other than the seed chan-server writes into a new draft, which a close
/// discards with nothing asked. Whitespace is text, as it is for the close
/// that discards an empty file: spaces and line ends are what the tab holds.
function holdsDraftText(t: FileTab): boolean {
  return t.content.length > 0 && t.content !== NEW_DRAFT_SEED && t.content !== NEW_DIAGRAM_SEED;
}

/// Whether `t` is a draft's tab that is missing its file and holds text that
/// is not a new draft's (`holdsDraftText`). The draft was the file of that
/// text, so the tab holds the only copy, whether it reads saved or not. While
/// this holds, the tab's recovery record is kept as an unsaved tab's is, and
/// its missing state shows the text and offers Save as new draft
/// (`saveGoneDraftAsNewDraft`).
export function holdsGoneDraftText(t: FileTab): boolean {
  return t.fileMissing !== null && isDraftTab(t) && holdsDraftText(t);
}

/// Whether `t` is the tab of a file other than a draft that is missing its
/// file and holds text, saved or not. The file was deleted, or moved where the
/// tab does not follow, so the tab may hold the only copy of that text. Any
/// text counts, whitespace too, as for the close that discards an empty file.
/// While this holds, the tab's recovery record is kept as an unsaved tab's
/// is, its close asks before it drops the text, and its missing state offers
/// Save here, which writes the text to the tab's path again.
export function holdsMissingFileText(t: FileTab): boolean {
  return t.fileMissing !== null && !isDraftPath(t.path) && t.content.length > 0;
}

/// Whether `t` is the tab of a file other than a draft that holds text, saved
/// or not, while a check of whether its file is there has had no answer
/// (`fileChecksUnanswered`), or while the watcher's word that the file was
/// removed waits for the live session that holds the tab (`removalsHeard`).
/// Its file may be gone, so the tab may hold the only copy of that text: its
/// close asks before it drops the text, as a missing file's does.
export function holdsUncheckedFileText(t: FileTab): boolean {
  return t.fileMissing === null && !isDraftPath(t.path) && t.content.length > 0 &&
    (fileChecksUnanswered.has(t.id) || removalsHeard.has(t.id));
}

/// Whether `t` holds text that may be its only copy: text the file is not
/// known to have (`holdsUnsavedText`), a missing file's text
/// (`holdsMissingFileText`), a gone draft's (`holdsGoneDraftText`), or the
/// text of a file a check has not answered for (`holdsUncheckedFileText`).
/// Nothing replaces or drops such text unasked: a re-open of the tab asks
/// first (`askReopenOverText`), a load that finds a file back at its path
/// with other text keeps it (`fileBackUnderText`), and a layout from another
/// window keeps the tab (`reconcileProtectedTab`).
export function holdsOnlyCopyText(t: FileTab): boolean {
  return holdsUnsavedText(t) || holdsMissingFileText(t) || holdsGoneDraftText(t) || holdsUncheckedFileText(t);
}

/// Ask before a re-open replaces the text of a missing file's tab that may
/// be its only copy (`holdsOnlyCopyText`): true where the tab holds none, or
/// the person agrees.
export async function askReopenOverText(tabId: string): Promise<boolean> {
  const t = liveFileTabById(tabId);
  if (!t) return false;
  if (!holdsOnlyCopyText(t)) return true;
  return uiConfirm({
    title: "Re-open?",
    message: "Re-open replaces this tab's text, which may be its only copy.",
    confirmLabel: "Re-open (replace this tab's text)",
    destructive: true,
  });
}

/// Whether the close of a tab whose draft is gone goes on. The draft was the
/// file of the tab's text, so once it is gone the tab holds the only copy of
/// that text, whether it reads saved or not. The close asks before it drops
/// text the tab has not saved, with the question the close of a workspace
/// file's missing tab asks, and before it drops saved text that is not a new
/// draft's seed, which it says is the only copy. A tab that holds nothing
/// unsaved and no text but that seed closes. All of it is read from the tab
/// the layout holds, which a move during the close's awaits can replace.
async function closeGoneDraftTab(tab: FileTab): Promise<boolean> {
  const live = liveFileTabById(tab.id) ?? tab;
  if (holdsUnsavedText(live)) return confirmCloseWithoutSaving([live]);
  if (!holdsDraftText(live)) return true;
  return uiConfirm({
    title: "Close without saving?",
    message: `${tabLabel(live)} holds the only copy of its text: its draft was moved or deleted. Its text will be lost.`,
    confirmLabel: "Close without saving",
    cancelLabel: "Keep editing",
    destructive: true,
  });
}

/// The decision of a draft's close, with its questions: a gone draft's tab
/// is asked about as a missing file's is; otherwise the draft is read, a new
/// draft nobody wrote in is discarded unasked (unless a save of it runs or
/// its editor holds input it could not read), and the draft dialog asks for
/// the rest. Nothing here writes or removes anything: the close's one save
/// ran in its drain, and the discard or promotion runs once the close owns
/// the page (`runDraftPlan`).
async function planDraftClose(tab: FileTab, read: () => CloseReading, extra: string | null): Promise<TabClosePlan> {
  // A draft whose backing file vanished (the user moved or deleted it
  // on disk) has nothing to inspect, save, or discard. Close it like
  // any missing-file tab instead of 404-ing on inspectDraft and
  // trapping the tab open (no Cmd+W / Ctrl+D / X would dismiss it):
  // at once where the tab holds nothing but a new draft's seed, and
  // after a question where it holds text, saved or not, since no draft
  // flow can save that text and the tab holds its only copy.
  if (tab.fileMissing) {
    read();
    return (await closeGoneDraftTab(tab)) ? { kind: "plain" } : { kind: "keep" };
  }
  // The reading the decision below is taken on: a new draft's discard nobody
  // is asked about is judged on the text as it is now, so typing while the
  // draft is read moves the page past this consent.
  read();
  try {
    const contentIsEmpty = tab.content.trim().length === 0;
    const isPristineSeed =
      !isDirty(tab) &&
      (tab.content === NEW_DRAFT_SEED || tab.content === NEW_DIAGRAM_SEED);
    const unsaved = !contentIsEmpty && isDirty(tab);
    // A drawing's unsaved text that does not parse is one the save refuses,
    // so the close runs no save and its dialog offers none: the draft can
    // still be discarded, where a refused save would keep the tab open.
    const unsavable =
      unsaved && isExcalidraw(tab.path) ? validateJsonBuffer(tab.content) : null;
    // Text a save could write that the close's save left unsaved keeps the
    // draft open, with its reason, rather than joining the dialog.
    if (unsaved && unsavable === null) {
      notifyUnsaved(tab);
      return { kind: "keep" };
    }
    const info = await decidingStale(tab.path, () => api.inspectDraft(tab.path));
    const live = liveFileTabById(tab.id) ?? tab;
    if (extra === null && (contentIsEmpty || isPristineSeed) && !info.has_attachments && !automationHeld(live)) {
      return { kind: "draft-discard" };
    }
    read();
    const decision = await uiDraftClose({
      path: tab.path,
      name: info.name,
      target: promoteDefaultPrefix() + draftDefaultTarget(info, tab.path),
      targetKind: promotesByFolder(info) ? "folder" : "file",
      hasAttachments: info.has_attachments,
      unsavable,
    });
    if (decision.action === "cancel") return { kind: "keep" };
    if (decision.action === "discard") return { kind: "draft-discard" };
    return { kind: "draft-promote", target: decision.target };
  } catch (e) {
    // The draft is gone, so there is nothing left to inspect, save or
    // discard: the tab closes as one whose file vanished does. Its text,
    // saved into the draft or not, is then the only copy, so the close asks
    // first.
    if (e instanceof DraftGoneError) {
      markFileMissing(liveFileTabById(tab.id) ?? tab);
      read();
      return (await closeGoneDraftTab(tab)) ? { kind: "plain" } : { kind: "keep" };
    }
    notify(
      reportUncertainOutcome("Draft close", e, refreshAfterDraftChange) ??
        `Draft close failed: ${(e as Error).message}`,
    );
    return { kind: "keep" };
  }
}

/// Say why a tab the close's save left unsaved stays: the reason on its save
/// line where there is one, and otherwise that its save still runs or did
/// not finish.
function notifyUnsaved(tab: FileTab): void {
  const live = liveFileTabById(tab.id) ?? tab;
  if (live.saveError) notify(namedSaveError(live, live.saveError));
  else if (untrack(() => savingTabs.has(live.tabLifetimeId))) notify(`${tabLabel(live)} was not saved because its save is still running.`);
  else notify(`${tabLabel(live)} was not saved because ${unsavedReason(null)}.`);
}

/// Run the draft's discard or promotion the person chose, once the close
/// owns the page: `done`, or `failed`, with the reason said. A stale
/// answer's retry is not sent while a save of the draft runs or its input is
/// unread.
async function runDraftPlan(
  tab: FileTab,
  plan: Extract<TabClosePlan, { kind: "draft-discard" | "draft-promote" }>,
): Promise<"done" | "failed"> {
  const mayRetry = () => !automationHeld(liveFileTabById(tab.id) ?? tab);
  try {
    if (plan.kind === "draft-discard") {
      await decidingStale(tab.path, () => api.discardDraft(tab.path), mayRetry);
      notify("Draft discarded");
      return "done";
    }
    // The close tried its one save in the drain; text still unsaved stays
    // with the draft rather than being promoted without it.
    if (isDirty(liveFileTabById(tab.id) ?? tab)) {
      notifyUnsaved(tab);
      return "failed";
    }
    const promoted = await decidingStale(tab.path, () => api.promoteDraft(tab.path, plan.target), mayRetry);
    notifyDraftPromoted(promoted.path);
    notify(`Draft saved to ${promotedDestination(promoted)}`);
    return "done";
  } catch (e) {
    if (e instanceof DraftGoneError) {
      // Its question comes with the next close: this one owns the page and
      // asks nothing more.
      markFileMissing(liveFileTabById(tab.id) ?? tab);
      notify(`${tabLabel(tab)}: its draft was moved or deleted. Close it again to decide about its text.`);
      return "failed";
    }
    notify(
      reportUncertainOutcome("Draft close", e, refreshAfterDraftChange) ??
        `Draft close failed: ${(e as Error).message}`,
    );
    return "failed";
  }
}

/// What a draft's close or save lists again when its discard or promotion
/// got no answer: the drafts, and the tree a promotion lands in.
function refreshAfterDraftChange(): Promise<unknown> {
  // Lazy import to break the eager cyclic dependency with store.svelte
  // (see the import-site comment at the top of this module).
  return Promise.all([refreshDrafts(), import("./store.svelte").then((m) => m.refreshTree())]);
}

/// Save the tab's unsaved text, wait for the save and answer whether the tab is saved. For a caller that must not go on with text the server lacks: a draft's close and its promotion, which keep an unsaved draft open instead of joining the ordinary close dialog, and a download or an export of an open draft, which read the server's copy. A tab left unsaved gets one notice: the reason on its save line where there is one, and otherwise what held the save. A pumped tab is saved only where its pump answered the Save as saved: a settled reading says the server holds the edits, not that the file does.
///
/// A Save answered as saved while other edits reached the server (`unproved`) leaves the tab not saved here: the server holds its text, but the file these callers read, download or promote is not proved to.
export async function saveTabEdits(tab: FileTab): Promise<boolean> {
  let held: SaveHold = null;
  notePersonWrite(tab.tabLifetimeId);
  try {
    held = await performSave(tab);
  } catch (e) {
    const live = tabOfLife(tab) ?? tab;
    sayClassicSaveFailure(live, e);
  }
  // The answer is of the life the save was asked for: a tab that closed
  // while it ran, or another opened under its id, is not known saved.
  const live = tabOfLife(tab);
  if (live === null) {
    notify(`${tabLabel(tab)} was not saved because the tab closed while its save ran.`);
    return false;
  }
  if (!isDirty(live) && (held === null || !pumpedLoad(live))) return true;
  // The server holds the edits, but its file is not proved to hold them, and these callers go on to read or move that file.
  if (held === "unproved" && !isDirty(live)) {
    notify(`${tabLabel(live)} is saved on the server, but other edits reached it meanwhile, so the file is not confirmed to hold its text.`);
    return false;
  }
  if (live.saveError) notify(namedSaveError(live, live.saveError));
  else notify(`${tabLabel(live)} was not saved because ${unsavedReason(held)}.`);
  return false;
}

/// What held a save that left its tab unsaved with no reason on the tab's
/// save line. A live session's unanswered push writes its reason there.
function unsavedReason(held: SaveHold): string {
  if (held === "refused") return "its live session refused the save";
  if (held === "paused") return "the connection to the server is down";
  if (held === "held") return "a close holds its writes while it decides";
  if (held === "unsettled") return "the server did not confirm that the file holds it";
  if (held === "moving") return SAVE_HERE_MOVING_REASON;
  return "its save did not finish";
}

/// Whether closing `tab` should auto-discard it as an empty editable file: a
/// tab that never held text, one that opened empty and is clean and empty
/// now, so its saved text and its text are both the empty string. Whitespace
/// is text: a file of spaces or line ends did not open empty, and a tab that
/// holds only them is not empty. A tab the person
/// emptied holds text the file is not known to have, empty as it is: it is
/// dirty, and its close saves it as any dirty tab's does, so a file another
/// writer changed since meets that save as the write conflict and is never
/// deleted under a buffer that does not name it. A file that is mid-load,
/// failed to load, or is missing is excluded (it may be non-empty on disk and
/// merely shown blank). Synchronous so a terminal / non-empty file short-
/// circuits in the close branch BEFORE any await, preserving the same-tick
/// confirm-dialog timing the close path relies on.
function shouldDiscardEmptyFileOnClose(tab: Tab): tab is FileTab {
  return (
    tab.kind === "file" &&
    !tab.loading &&
    !tab.error &&
    !tab.fileMissing &&
    tab.openedEmpty === true &&
    tab.content === "" &&
    !holdsUnsavedText(tab)
  );
}

/// How the close's discard of an empty file ended: the file deleted (or gone
/// already), kept (it is not empty, or the server removed nothing while the
/// workspace's editors close), or the delete failed.
type EmptyFileDiscard = "deleted" | "kept" | "failed";

/// Delete an empty editable file on close -- the generalization of the draft
/// empty-discard above -- silently (no confirm prompt, a brief toast). Deletes
/// via `api.remove` directly, not fileOps.remove (which prompts and recursively
/// closes path-matching tabs). The delete asks for an empty file, so the files
/// route keeps a file another writer filled since the tab read it empty, and
/// the close deletes no one's text; the tab closes all the same and the
/// status line says the file was kept.
/// Answers "deleted" or "kept" -- the caller then skips confirmCloseTabs and
/// removes the tab, a deleted file leaving nothing to reopen -- or "failed",
/// so the close falls back to a normal path and the tab is not trapped.
async function discardEmptyFileOnClose(tab: FileTab): Promise<EmptyFileDiscard> {
  // Detach the tab's live session BEFORE the remove: a live session's detach flush racing the delete could resurrect the file (the server's reconciler stops the flush clock on Removed, but only if the detach has landed by then).
  releaseDocSessionForTab(tab.id, true);
  const name = basename(tab.path);
  try {
    await api.remove(tab.path, { ifEmpty: true });
  } catch (e) {
    if (e instanceof ApiError && e.status === 409 && apiErrorCode(e) === "file_not_empty") {
      // The route judges the file after moving it aside, so a file filled
      // meanwhile whose name another file took is kept beside that name,
      // at the root-relative path the refusal names: the tab's path now
      // holds the other file, and the line says where this one went.
      const data = e.data as { kept_as?: string | null } | null;
      notify(
        typeof data?.kept_as === "string"
          ? `Closed ${name} without deleting the file: it is not empty, and another file took its name, so it is kept as ${data.kept_as}`
          : `Closed ${name} without deleting the file: it is not empty`,
      );
      return "kept";
    }
    // While a close of the workspace's editors is under way (a removal's or
    // a turn-off's hold, a reset, an import, a stop) the route removes
    // nothing and answers 503, as every 503 of this route removes nothing:
    // the file is kept and the tab still closes. The delete is not sent
    // again, since the file was empty and keeping it loses nothing.
    //
    // The route also answers 503 `path_busy` while another operation holds the path for a moment, which says nothing of the workspace closing, so the line names the path's being busy instead.
    if (e instanceof ApiError && e.status === 503) {
      notify(
        apiErrorCode(e) === "path_busy"
          ? `Closed ${name} without deleting the file: the path is busy`
          : `Closed ${name} without deleting the file: the workspace is closing or being reset`,
      );
      return "kept";
    }
    // A file already gone is as discarded.
    if (!(e instanceof ApiError && e.status === 404)) return "failed";
  }
  clearCaretsUnder(tab.path);
  forgetLinkKinds();
  notify(`Discarded empty file ${name}`);
  return "deleted";
}

export async function saveDraftTabToWorkspace(tab: FileTab): Promise<boolean> {
  if (!isDraftTab(tab)) return false;
  try {
    // Lazy import to break the eager cyclic dependency with
    // store.svelte (see the import-site comment at the top of this
    // module). Resolved at user-action time, never at module-eval.
    const { uiPathPrompt } = await import("./store.svelte");
    if (isDirty(tab)) {
      if (!(await saveTabEdits(tab))) return false;
    }
    const info = await decidingStale(tab.path, () => api.inspectDraft(tab.path));
    // The draft Save reuses PathPromptModal (autocomplete, live status
    // row, pre-flight validation). The dialog asks for what the window's
    // server takes as the target:
    //   - a FILE path (`.md` auto-append + the editable-text check) for a
    //     lone draft, and in a workspace window for every draft: its
    //     server puts a draft with attachments (pasted images, files
    //     written into the draft) into a folder it names after the
    //     chosen file's stem, which the notice says.
    //   - a DIRECTORY (modal's `folder` Dir-only mode: no `.md` append,
    //     trailing `/` allowed) for a draft with attachments in a
    //     standalone window, whose server takes the folder itself.
    const target = promotesByFolder(info)
      ? await uiPathPrompt({
          title: `save draft to ${promoteDestinationNoun()} (directory)`,
          defaultValue: info.name
            ? `${promoteDefaultPrefix()}${info.name}/`
            : promoteDefaultPrefix(),
          kind: "folder",
          mode: "create",
          notice:
            "This draft has attachments, so the whole draft directory " +
            "is saved as a directory at the path below.",
        })
      : await uiPathPrompt({
          title: `save draft to ${promoteDestinationNoun()} (.md added if no extension)`,
          defaultValue: promoteDefaultPrefix() + draftDefaultTarget(info, tab.path),
          kind: "file",
          mode: "create",
          // Same editable-text gate as `fileOps.createFile`: reject
          // non-editable targets in the dialog so the error surfaces
          // before the close instead of after.
          validate: (path) =>
            isEditableText(path)
              ? null
              : `'${path}' is not an editable text file (only .md and .txt)`,
          ...(info.has_attachments
            ? {
                notice:
                  "This draft has attachments, so it is saved as a folder named " +
                  "after the file below, with the draft and its attachments inside.",
              }
            : {}),
        });
    if (target === null) return false;
    // The modal resolved and validated the path (`.md` append for the
    // file case, trailing-slash folder for the dir case). `promoteDraft`
    // takes it verbatim.
    if (isDirty(tab)) {
      if (!(await saveTabEdits(tab))) return false;
    }
    const promoted = await decidingStale(tab.path, () => api.promoteDraft(tab.path, target));
    notifyDraftPromoted(promoted.path);
    await reloadPromotedDraftTab(tab, promotedEditorPath(promoted));
    notify(`Draft saved to ${promotedDestination(promoted)}`);
    return true;
  } catch (e) {
    if (e instanceof DraftGoneError) markFileMissing(liveFileTabById(tab.id) ?? tab);
    notify(
      reportUncertainOutcome("Draft save", e, refreshAfterDraftChange) ??
        `Draft save failed: ${(e as Error).message}`,
    );
    return false;
  }
}

/// The Save as new draft that is out for a tab, by the tab's lifetime, as a
/// promise that ends where it does and never rejects: a second ask of that
/// life makes no second draft, and a close of the tab reads it as a save
/// that runs (`writesOut`). Reactive, for `saveInFlightOrFailed`.
const newDraftSaves = new SvelteMap<string, Promise<void>>();

/// What stops a Save as new draft between two of its requests: the tab's
/// life ended (`closed`), or a close refuses the tab's writes (`held`).
class NewDraftSaveStopped extends Error {
  constructor(readonly why: "closed" | "held") {
    super(why === "held" ? "a close holds the tab's writes while it decides" : "the tab closed");
  }
}

/// A draft a Save as new draft made for a tab and did not move the tab onto,
/// since its write failed or got no answer: `from` is the gone draft it was
/// made for, and `sent` each text an ask of the tab sent it, any of which may
/// have been written with no answer heard.
interface DraftMadeForGoneTab {
  from: string;
  path: string;
  name: string;
  sent: string[];
}

/// Those drafts by the life of their tab, kept for the tab's next ask, which
/// writes into the one it made instead of making another.
const draftsMadeForGoneTabs = new Map<string, DraftMadeForGoneTab>();

/// Let go of the drafts kept for tabs that have closed: no ask of theirs
/// comes for them.
function letGoOfDraftsMadeForClosedTabs(): void {
  const open = new Set(openFileTabs().map((t) => t.tabLifetimeId));
  for (const lifetime of draftsMadeForGoneTabs.keys()) {
    if (!open.has(lifetime)) draftsMadeForGoneTabs.delete(lifetime);
  }
}

/// Take the draft kept for `lifetime`, a tab on the gone draft `from`, out of
/// the kept ones: the ask that takes it keeps it again only if it fails, so
/// none is kept for a tab that moved onto its draft. One made for another
/// gone draft than the tab is on now is let go, since it may hold that
/// draft's text.
function takeDraftMadeFor(lifetime: string, from: string): DraftMadeForGoneTab | null {
  const made = draftsMadeForGoneTabs.get(lifetime) ?? null;
  draftsMadeForGoneTabs.delete(lifetime);
  return made !== null && made.from === from ? made : null;
}

/// Read a draft kept for a tab, to write into it again. Answers the read
/// where the draft holds what the tab's asks left in it: the seed it was made
/// with, or a text one of them sent. Answers null where the draft is gone, or
/// holds any other text: another tab, window or program wrote there since,
/// so it is no longer this tab's to write into. A read that fails another
/// way throws, since it says nothing of the draft.
async function readDraftMadeFor(made: DraftMadeForGoneTab): Promise<FileResponse | null> {
  let back: FileResponse;
  try {
    back = await decidingStale(made.path, () => api.read(made.path));
  } catch (e) {
    if (isMissingFileError(e)) return null;
    throw e;
  }
  const seed = isExcalidraw(made.path) ? NEW_DIAGRAM_SEED : NEW_DRAFT_SEED;
  return back.content === seed || made.sent.includes(back.content) ? back : null;
}

/// Save the text of a tab whose draft is gone as a new draft and move the tab
/// to it: the missing state's Save as new draft. Answers whether the text was
/// written.
///
/// The draft that is gone has nothing left to inspect, save or promote, so
/// nothing is asked of it. A new draft is made, a drawing's for a drawing,
/// and the tab's text is written into it whole, whitespace and line ends as
/// the tab holds them. Only then does the tab move: it takes the new draft's
/// path and the write's answer as its base (the text written as its saved
/// text, the file's time as its token), so it is no longer missing its file
/// and reads saved, and what it held of the file that went ends as it does at
/// an accepted save. It keeps its mode where the new draft's file has it. A
/// load still reading the gone draft ends there: its answer would mark the
/// tab missing on the draft the tab is on by then. A tab that left the gone
/// draft while the write was out (closed, or moved to the file its draft
/// was saved as) is left as it is, and the new draft holds a copy of its
/// text.
///
/// While it is out it reads as a save of the tab that runs, so a close of
/// the tab waits on it within its drain. A close that holds the
/// tab's writes, froze it or discarded its copies refuses it: asked for
/// then, it does nothing, and between two of its requests it stops there
/// with the reason said, as it stops, with nothing said, once the tab
/// closed. A write that was already out when a close froze the tab lands in
/// the new draft and the tab stays as the close captured it.
///
/// A step that fails leaves the tab as it was, missing its file with its
/// text, and the status line says why. So does a drawing's text that does
/// not parse, which no save writes: a board opened over it could replace it.
///
/// A draft made before its write failed or got no answer is kept for the
/// tab, so the tab's next ask makes no second draft, which could hold the
/// text twice where the first write landed. That ask reads the draft it
/// made. Where it holds the seed it was made with, or a text the tab sent
/// it, the ask writes the tab's text into it again, naming what it read, so
/// a change another writer makes after the read is met as the write conflict
/// and not replaced. Where it is gone or holds other text, it is let go and
/// a new draft is made. A draft whose making got no answer in time is one
/// the page cannot name: the server may have made it, holding only a new
/// draft's seed, and the next ask makes another. A workspace's window lists
/// its drafts again after either failure, so such a draft shows with the
/// others.
export async function saveGoneDraftAsNewDraft(tabId: string): Promise<boolean> {
  letGoOfDraftsMadeForClosedTabs();
  const tab = liveFileTabById(tabId);
  if (!tab || !holdsGoneDraftText(tab)) return false;
  const lifetime = tab.tabLifetimeId;
  notePersonWrite(lifetime);
  // A close that holds the tab's writes, froze it or discarded its copies
  // decides what becomes of its text: nothing is made or written meanwhile.
  if (untrack(() => newDraftSaves.has(lifetime)) || closeRefusesWrite(tab)) return false;
  const from = tab.path;
  const content = tab.content;
  const drawing = isExcalidraw(from);
  const unparsed = drawing ? validateJsonBuffer(content) : null;
  if (unparsed !== null) {
    notify(`Save as new draft failed: ${DRAWING_PARSE_FAILURE_PREFIX}${unparsed})`);
    return false;
  }
  let ended: () => void = () => {};
  const out = new Promise<void>((resolve) => (ended = resolve));
  newDraftSaves.set(lifetime, out);
  // Each request takes a round trip, in which the tab can close, a tab can
  // open under its id, and a close can come to refuse its writes: the next
  // request goes only for the life that asked, and only while none does.
  const stopUnlessStillAsked = (): void => {
    const now = tabOfLife(tab);
    if (!now || now.path !== from || !holdsGoneDraftText(now) || now.content !== content) throw new NewDraftSaveStopped("closed");
    if (closeRefusesWrite(now)) throw new NewDraftSaveStopped("held");
  };
  let made = takeDraftMadeFor(lifetime, from);
  let stayed = false;
  try {
    let written: FileWriteResponse;
    try {
      let base: FileResponse | null = null;
      if (made !== null) {
        base = await readDraftMadeFor(made);
        if (base === null) made = null;
        stopUnlessStillAsked();
      }
      if (made === null) {
        const created = drawing ? await api.createDiagram() : await api.createDraft();
        made = { from, path: created.path, name: created.name, sent: [] };
        // This window knows of the draft from here: a list asked for before
        // the draft existed does not have it, and is not read as saying it is
        // gone once the tab is on it.
        noteDraftBorn(made.path);
        stopUnlessStillAsked();
      }
      // Noted before the write goes out, which can land with no answer heard.
      if (!made.sent.includes(content)) made.sent.push(content);
      written = base === null
        ? await api.write(made.path, content)
        : await api.write(made.path, content, base.mtime_ns ?? null, base.mtime ?? null,
            base.authority_version ?? null, base.content, base.authority_epoch ?? null);
    } catch (e) {
      // The text is not known to be written, whatever became of the draft. One
      // that was made is kept for the tab's next ask. A workspace's window
      // lists its drafts again, which shows that draft, or one whose making
      // got no answer in time if it is there. A standalone tenant serves no
      // list: its window's tree shows a draft when it next lists the drafts
      // directory.
      const relist = isDraftClientPath(from) ? refreshDrafts : null;
      if (made) {
        draftsMadeForGoneTabs.set(lifetime, made);
        void relist?.();
      }
      // A tab that closed has nobody left to tell.
      if (e instanceof NewDraftSaveStopped && e.why === "closed") return false;
      const why = e instanceof NewDraftSaveStopped
        ? e.message
        : reportUncertainOutcome("making the new draft", e, relist) ?? (e as Error).message;
      notify(`Save as new draft failed: ${why}`);
      return false;
    }
    const live = tabOfLife(tab);
    if (live && live.path === from && holdsGoneDraftText(live)) {
      // The text is in the new draft, and a close that froze the tab
      // meanwhile keeps or discards the tab as it captured it: the tab stays
      // on the gone draft, and the draft made is kept for its next ask.
      if (closeBarrierRefuses({ lifetimes: [lifetime] })) {
        draftsMadeForGoneTabs.set(lifetime, made);
        stayed = true;
      } else {
        moveOntoNewDraft(live, made, content, written);
      }
    }
  } finally {
    if (untrack(() => newDraftSaves.get(lifetime)) === out) newDraftSaves.delete(lifetime);
    ended();
  }
  notify(
    stayed
      ? `The text is saved in the new draft ${made.name}. The tab stays as it is while a close holds it.`
      : `Saved as new draft ${made.name}`,
  );
  try {
    // Lazy import to break the eager cyclic dependency with store.svelte
    // (see the import-site comment at the top of this module).
    const { noteDraftCreated } = await import("./store.svelte");
    await noteDraftCreated(made.path);
  } catch (e) {
    console.warn("[chan] listing the new draft failed", e);
  }
  return true;
}

/// Move `live`, a tab on a gone draft, onto the draft `made` for it, whose
/// write of `content` answered `written`: the tab takes that draft's path
/// and the write's answer as its base.
function moveOntoNewDraft(live: FileTab, made: DraftMadeForGoneTab, content: string, written: FileWriteResponse): void {
  if (live.loading) {
    endLoadKeepingText(live, `Reload of ${tabLabel(live)} ended: its text was saved as the new draft ${made.name}.`);
  }
  const pathKind = classifyPath(made.path);
  // A draft's text is never a hub's.
  retireTabDoc(live.id);
  live.path = made.path;
  live.fileKind = pathKind === "document" || pathKind === "text" ? pathKind : "document";
  if (!isModeValidForPath(live.mode, live.path, live.fileKind)) {
    live.mode = defaultModeForPath(live.path, live.fileKind);
  }
  live.saved = content;
  live.openedEmpty = false;
  live.savedMtime = written.mtime ?? null;
  live.savedMtimeNs = written.mtime_ns ?? null;
  live.authorityVersion = written.authority_version ?? null;
  live.authorityEpoch = written.authority_epoch ?? null;
  live.diskConflicted = written.disk_conflicted ?? false;
  live.error = null;
  live.fileMissing = null;
  live.fsWritable = true;
  live.externalChange = false;
  live.refusedUnwritten = false;
  live.unresolvedLivePush = false;
  endUnsavedMark(live, "classic-save");
  overwritePending.delete(live.tabLifetimeId);
  // An answer that names the file's time gives the tab a token.
  if (namesFileTime(written)) live.createOnly = false;
}

export async function closeTabsInPane(
  paneId: string,
  opts?: CloseTabsOptions,
): Promise<boolean> {
  const p = pane(paneId);
  const side = paneSide(p);
  const closing = [...mutablePaneTabs(p, side)];
  if (closeBarrierRefuses(paneTouch([p.id], closing), opts?.byOp)) return false;
  if (opts?.force || opts?.byOp !== undefined) {
    if (!(await runTerminalCloseSinks(closing))) return false;
    dropTabsById(stillNamed(closing));
    return true;
  }
  return closeTabsUnderSlot([p.id], closing, (verified) => dropTabsById(verified));
}

/// The ids of `tabs` that still name them once a forced close's wait on its
/// shells ended. A forced close asks nothing, so it has no decision to go
/// back on, and still removes only the tabs it was called for: a file tab
/// opened under one of their ids meanwhile is another tab, and stays.
function stillNamed(tabs: readonly Tab[]): Set<string> {
  return new Set(tabs.flatMap((t) => liveTarget(t)?.id ?? []));
}

/// The close of `closing` in `panes` under the close's slot, ended as it
/// went (`closeTabsOwned`). False when another close holds the page.
async function closeTabsUnderSlot(panes: readonly string[], closing: readonly Tab[], remove: (ids: ReadonlySet<string>) => void): Promise<boolean> {
  const owned = await takeClose(panes, closing);
  if (owned === null) return false;
  let outcome: "removed" | "restored" = "restored";
  try {
    if (await closeTabsOwned(owned, closing, remove)) outcome = "removed";
  } finally {
    endClose(owned, outcome);
  }
  return outcome === "removed";
}

/// Run pane-close consent without ending sessions or removing tabs. A native
/// window close owns that cleanup only after its separate admission succeeds.
export async function confirmPaneClose(paneId: string, opts?: CloseTabsOptions): Promise<boolean> {
  const p = pane(paneId);
  return confirmCloseTabs([...paneTabs(p, "a"), ...paneTabs(p, "b")], opts);
}

/// "Close pane" button. Closes the tabs the pane held when the button was
/// pressed, wherever they are by the time the prompt resolves, and then:
///   - non-root: collapses the pane if it ended up empty, and the sibling
///     takes the parent split's place. A tab that arrived while the prompt
///     was open keeps the pane on screen.
///   - root pane: there must always be at least one pane on screen, so it
///     stays and shows the empty "no file open" state.
/// A forced close detaches each file tab's live session before the tab goes,
/// so a live board's waiting stroke is dropped as a forced tab close drops it,
/// and a text tab's edit still queued behind a push with it. `linger` keeps
/// the release an unforced close makes.
export async function closePane(
  paneId: string,
  opts?: ClosePaneOptions,
): Promise<boolean> {
  const p = pane(paneId);
  const closing = [...paneTabs(p, "a"), ...paneTabs(p, "b")];
  if (closeBarrierRefuses(paneTouch([p.id], closing), opts?.byOp)) return false;
  if (opts?.force || opts?.byOp !== undefined) {
    if (!(await runTerminalCloseSinks(closing))) return false;
    dropTabsById(stillNamed(closing), opts?.force === true && opts.linger !== true);
  } else if (!(await closeTabsUnderSlot([p.id], closing, (verified) => dropTabsById(verified)))) {
    return false;
  }
  collapseIfEmptied(paneId);
  return true;
}

/// Emptiness is read from the node the layout holds now, not from the object
/// captured before the awaits. A tab that arrived while the prompt was open
/// keeps the pane alive, so the collapse is conditional.
function collapseIfEmptied(paneId: string): void {
  const live = layout.nodes[paneId];
  if (live?.kind === "leaf" && !paneHasAnyTabs(live)) {
    live.side = "a";
    if (paneId !== layout.rootId) {
      collapseEmptyPane(paneId);
    }
  }
}

/// What a `cs pane close` did, for its reply: the tabs it closed, those it
/// left with why, the shells whose close it sent with no answer yet when its
/// time ran out, and, for a forced close, the tabs whose recovery copy could
/// not be stored. `busy`: another close held the page, so nothing was tried.
export interface CliCloseReport {
  closed: string[];
  blocked: { tab: string; reason: string }[];
  unconfirmed: string[];
  copyFailures: { tab: string; reason: string }[];
  busy: boolean;
}

/// The reason a `cs pane close` gives for a tab it left because the tab
/// holds edits at risk that the caller's own reason does not name.
const CLI_UNCONFIRMED = "unconfirmed edits";
/// The reason it gives for a tab that changed, closed or reopened while it
/// ran.
const CLI_CHANGED = "changed during close";
/// The reason it gives for a tab it left because its time ran out.
const CLI_OUT_OF_TIME = "the close ran out of time";

function cliTitle(tab: Tab): string {
  return tab.kind === "file" ? basename(tab.path) : tab.title;
}

/// Run a `cs pane close` (one tab, one pane, or every pane), within one
/// absolute budget of `LOCAL_DRAIN_MS` from the page's receipt of the
/// command (`receivedAt`), with no question: the reply goes by then.
///
/// The targets are read once, here, and each is checked again after every
/// wait: a tab that closed, reopened or changed answers blocked (`changed
/// during close`). Without `force` a tab blocks when `blockReason` gives a
/// reason (a live shell, text that may be the only copy) or when the close
/// holds it at risk after its drain (`unconfirmed edits`), and a close with
/// any block closes nothing; a tab edited since the receipt answers
/// `changed during close` unless `blockReason` already blocked it then. With `force` every copy is stored as far as it can be and each
/// one that could not be is reported, no copy is removed, and the tabs close.
/// Force waives that proof and nothing else: a target that is no longer the
/// tab the receipt read (another life under its id, another shell, an edit
/// of the person's since) is left, blocked as `changed during close`, while
/// what already closed is reported as closed; and a close that is no longer
/// the page's closes nothing more.
/// A shell whose close is sent with no answer by the end of the budget is
/// listed as unconfirmed (its tab goes, as a sent close does), and nothing
/// after it is tried. `tabIds` are the tabs it closes; `paneIds` the panes it
/// empties, collapsed once empty, or none for one tab's close. `detach`
/// releases each file tab's live session before it goes.
export async function closeFromCli(request: {
  tabIds: readonly string[];
  paneIds: readonly string[];
  force: boolean;
  detach: boolean;
  receivedAt: number;
  blockReason: (tab: Tab) => string | null;
}): Promise<CliCloseReport> {
  const report: CliCloseReport = { closed: [], blocked: [], unconfirmed: [], copyFailures: [], busy: false };
  const targets = request.tabIds.flatMap((id) => locateTab(id)?.tab ?? []);
  const panes = [...new Set([...request.paneIds, ...request.tabIds.flatMap((id) => locateTab(id)?.paneId ?? [])])];
  const atReceipt = readAtReceipt(targets, request.blockReason);
  const owned = await takeClose(panes, targets, request.receivedAt);
  if (owned === null) {
    report.busy = true;
    return report;
  }
  for (const [id, receipt] of atReceipt) if (receipt.shell !== null) owned.shells.set(id, receipt.shell);
  const removed = new Set<string>();
  const spliced = new Set<string>();
  let stayed = false;
  // Runs in the step that checked the tabs it names, and once more at the
  // end, for a shell whose close was sent before a later step threw. An id
  // that names another tab by then (a shell started under the id of one
  // this close ended) is left where it is, and the reply says so.
  const remove = () => {
    for (const tab of targets) {
      if (!removed.has(tab.id) || spliced.has(tab.id)) continue;
      spliced.add(tab.id);
      const live = liveTarget(tab, owned.shells);
      if (live === null) {
        if (locateTab(tab.id) !== null) {
          stayed = true;
          report.blocked.push({ tab: cliTitle(tab), reason: CLI_CHANGED });
        }
        continue;
      }
      if (request.paneIds.length === 0) {
        spliceClosedTab(live.id, { movingOut: false, movedSession: null, discarded: false, keptDraft: draftFileStays(live) });
      } else {
        dropTabsById(new Set([live.id]), request.detach);
      }
    }
  };
  try {
    await runCliClose(owned, targets, request, owned.deadline, report, removed, atReceipt, remove);
  } finally {
    remove();
    for (const paneId of request.paneIds) collapseIfEmptied(paneId);
    endClose(owned, removed.size === targets.length && !stayed ? "removed" : "restored");
  }
  return report;
}

/// What a target of a `cs pane close` was at its receipt: its edit count,
/// a terminal's shell, and whether the caller's own reason blocked it then.
interface AtReceipt {
  readonly edits: number;
  readonly shell: Shell | null;
  readonly blocked: boolean;
}

/// The targets of a `cs pane close` as they are at its receipt. The input
/// their editors hold is read first, so what was typed or drawn before the
/// command is the target's at the receipt. Under another close's barrier
/// nothing is read: that close holds the page, and this one is refused.
function readAtReceipt(targets: readonly Tab[], blockReason: (tab: Tab) => string | null): Map<string, AtReceipt> {
  if (closeBarrierOp() === null) {
    const mounted = new Set(editFlushTabIds());
    for (const tab of targets) {
      if (tab.kind === "file" && mounted.has(tab.id)) noteInputHold(tab.id, holdTabEdits(tab.id));
    }
    try {
      flushSync();
    } catch (err) {
      // The drain reads the input again before anything is judged.
      console.error("[chan] pane close: flushing pending updates failed", err);
    }
  }
  return new Map(
    targets.map((t) => [t.id, {
      edits: t.kind === "file" ? localEditRevision(t.tabLifetimeId) : 0,
      shell: t.kind === "terminal" ? terminalCloseIdentity(t) : null,
      blocked: blockReason(t) !== null,
    }]),
  );
}

/// Why an unforced `cs pane close` leaves `tab`, or null. A target the
/// caller's own reason blocked at the receipt keeps the reasons it had. One
/// whose edits moved since the receipt changed during the close, even when
/// it now holds unsaved text too. Any other gives the caller's reason now,
/// or `unconfirmed edits` while the close holds it at risk.
function cliBlockReason(
  tab: Tab,
  receipt: AtReceipt | undefined,
  blockReason: (tab: Tab) => string | null,
  atRisk: ReadonlySet<string>,
): string | null {
  if (receipt !== undefined && !receipt.blocked && tab.kind === "file" && localEditRevision(tab.tabLifetimeId) !== receipt.edits) {
    return CLI_CHANGED;
  }
  return blockReason(tab) ?? (tab.kind === "file" && atRisk.has(tab.tabLifetimeId) ? CLI_UNCONFIRMED : null);
}

/// The steps of a `cs pane close` (`closeFromCli`), filling `report` and
/// naming in `removed` the tabs to remove; `remove` removes them, called in
/// the step that last checked the file tabs among them.
async function runCliClose(
  owned: OwnedClose,
  targets: readonly Tab[],
  { force, blockReason }: { force: boolean; blockReason: (tab: Tab) => string | null },
  deadline: number,
  report: CliCloseReport,
  removed: Set<string>,
  atReceipt: ReadonlyMap<string, AtReceipt>,
  remove: () => void,
): Promise<void> {
  // A forced close sends nothing an editor held: it stores every copy as far
  // as it can and closes. An unforced one drains as any close does.
  let reading: CloseReading | null;
  if (force) {
    storeEditsForRecovery();
    reading = owned.state.readClose({ kind: "lifetimes", lifetimes: owned.lifetimes });
  } else {
    reading = await drainClose(owned, targets, false);
  }
  if (reading === null) {
    for (const tab of targets) report.blocked.push({ tab: cliTitle(tab), reason: CLI_CHANGED });
    return;
  }
  // The tab the layout holds for a target while it is what the receipt read:
  // the same life or shell, and, for a forced close, with no edit of the
  // person's since (an unforced one answers for edits by its own reasons and
  // its checks against the consent).
  const unchanged = (tab: Tab): Tab | null => {
    const live = liveTarget(tab, owned.shells);
    if (live === null) return null;
    if (force && live.kind === "file" && localEditRevision(live.tabLifetimeId) !== atReceipt.get(tab.id)?.edits) return null;
    return live;
  };
  // Force waives unread input, never the barrier or the check that the
  // decision still covers these tabs after a terminal answered.
  const current = (): boolean =>
    owned.cp.checkLocalClose(owned.close, { needStored: false, allowUncapturedInput: force }).kind === "ok";
  const standing = targets.filter((t) => unchanged(t) !== null);
  for (const tab of targets) if (!standing.includes(tab)) report.blocked.push({ tab: cliTitle(tab), reason: CLI_CHANGED });
  const atRisk = new Set(reading.atRisk);
  if (!force) {
    for (const tab of standing) {
      const live = liveTarget(tab) ?? tab;
      const reason = cliBlockReason(live, atReceipt.get(tab.id), blockReason, atRisk);
      if (reason !== null) report.blocked.push({ tab: cliTitle(live), reason });
    }
    if (report.blocked.length > 0) return;
  } else {
    for (const tab of standing) {
      if (tab.kind !== "file" || !atRisk.has(tab.tabLifetimeId)) continue;
      const status = storeCopyNow(tab.tabLifetimeId);
      if (!status.stored) report.copyFailures.push({ tab: cliTitle(tab), reason: status.failure ?? "error" });
    }
  }
  owned.cp.recordLocalConsent(owned.close, owned.state.readClose({ kind: "lifetimes", lifetimes: owned.lifetimes }));
  if (!current()) {
    for (const tab of standing) report.blocked.push({ tab: cliTitle(tab), reason: CLI_CHANGED });
    return;
  }
  let stopped: string | null = null;
  for (const tab of standing) {
    if (tab.kind !== "terminal") continue;
    const live = stopped === null ? unchanged(tab) : null;
    if (stopped !== null || live === null || live.kind !== "terminal") {
      report.blocked.push({ tab: cliTitle(tab), reason: stopped ?? CLI_CHANGED });
      continue;
    }
    if (Date.now() >= deadline) {
      stopped = CLI_OUT_OF_TIME;
      report.blocked.push({ tab: cliTitle(tab), reason: stopped });
      continue;
    }
    const answer = await answeredBy(runTerminalCloseSink(live), deadline);
    if (answer === "late") {
      // The close was sent: its tab goes, and the reply says no answer came.
      report.unconfirmed.push(cliTitle(tab));
      removed.add(tab.id);
      stopped = CLI_OUT_OF_TIME;
    } else if (!answer) {
      report.blocked.push({ tab: cliTitle(tab), reason: "the terminal refused to close" });
      stopped = "a terminal refused to close";
    } else {
      report.closed.push(cliTitle(tab));
      removed.add(tab.id);
    }
    if (stopped === null && force && !current()) stopped = CLI_CHANGED;
  }
  const others = standing.filter((t) => t.kind !== "terminal");
  if (stopped === null && !(force ? current() : stepStands(owned))) stopped = CLI_CHANGED;
  for (const tab of others) {
    if (stopped !== null || unchanged(tab) === null) {
      report.blocked.push({ tab: cliTitle(tab), reason: stopped ?? CLI_CHANGED });
      continue;
    }
    report.closed.push(cliTitle(tab));
    removed.add(tab.id);
  }
  remove();
}

/// `answer`'s value, or `late` when `deadline` passes first.
function answeredBy<T>(answer: Promise<T>, deadline: number): Promise<T | "late"> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  return Promise.race([
    answer,
    new Promise<"late">((resolve) => {
      timer = setTimeout(() => resolve("late"), Math.max(0, deadline - Date.now()));
    }),
  ]).finally(() => clearTimeout(timer));
}

/// Reorder a tab within its pane. `toIndex` is the destination index
/// in the post-removal array (so e.g. moving tab 0 to index 2 in a
/// list of 4 tabs lands the tab as the new index 2). `onSide` is the side
/// reordered, the pane's visible one unless given. A pane only Hybrid Nav's
/// draft has holds no tab of the layout's, so nothing is reordered there.
export function reorderTab(
  paneId: string,
  tabId: string,
  toIndex: number,
  onSide?: PaneSide,
  byOp?: string,
): void {
  const p = paneUnlessDraftOnly(paneId);
  if (!p) return;
  const side = onSide ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const from = tabs.findIndex((t) => t.id === tabId);
  if (from < 0) return;
  if (closeBarrierRefuses(paneTouch([p.id], [tabs[from]!]), byOp)) return;
  const clamped = Math.max(0, Math.min(toIndex, tabs.length - 1));
  if (from === clamped) return;
  // Snapshot the tab before splicing so the proxied entry doesn't get
  // re-wrapped in a way that confuses callers (see moveTab below).
  const src = tabs[from]!;
  // The pane keeps the board and hands it the copy, and a board whose buffer
  // is not its own last serialization seeds again from the copy's buffer, so
  // the copy takes its input first.
  flushTabEdits([src]);
  const moved = cloneTab(src);
  tabs.splice(from, 1);
  tabs.splice(clamped, 0, moved);
  setPaneActiveTabId(p, moved.id, side);
  draftFollowsMove(moved);
}

/// Keys of every member of a union, rather than the keys they share.
type KeysOfUnion<T> = T extends unknown ? keyof T : never;

type TabFieldName = KeysOfUnion<Tab>;

/// Every field any tab kind declares, each marked carry or drop. The mapped
/// type is the point: a field added to any `Tab` type without a line here does
/// not compile, so the decision has to be written down. The clone itself is a
/// spread, so an undecided field would be carried in silence; what this table
/// removes is the silence, not the carry. Cloning runs on every reorder and
/// cross-pane move, and on every tab that is not a file tab at Hybrid Nav's
/// entry and commit, and it also builds the reopen record, so one wrong line
/// here reaches live state and the per-window session blob together.
///
/// Two things it does not decide. It is keyed by field name across the whole
/// union rather than by kind and field, so the first kind to declare a name
/// settles it for every kind that later reuses it, and several names are
/// shared already. A per-kind table would catch that, at the cost of one line
/// per kind that declares a field instead of one per name. And it chooses
/// carry or drop, not depth: how deep a carried container is copied is decided
/// by the per-kind block in `cloneTab`.
const TAB_CLONE_DECISIONS: Record<TabFieldName, "carry" | "drop"> = {
  authorityEpoch: "carry",
  authorityVersion: "carry",
  autoRotate: "carry",
  broadcastEnabled: "carry",
  broadcastTargetIds: "carry",
  caret: "carry",
  carouselSlide: "carry",
  cliCommandPending: "carry",
  cliReloadNotice: "carry",
  codeBlocksCollapsed: "carry",
  content: "carry",
  controlledTerminal: "carry",
  createOnly: "carry",
  createdAt: "carry",
  cwd: "carry",
  depth: "carry",
  disabledSlots: "carry",
  diskConflicted: "carry",
  diskConflictMtimeNs: "carry",
  diskConflictSide: "carry",
  doc: "carry",
  error: "carry",
  expanded: "carry",
  extensionId: "carry",
  externalChange: "carry",
  fileKind: "carry",
  fileMissing: "carry",
  filters: "carry",
  fsWritable: "carry",
  group: "carry",
  highlightTrailingWhitespace: "carry",
  id: "carry",
  inspectorOpen: "carry",
  inspectorWidth: "carry",
  indexingSelectedId: "carry",
  indexingExpanded: "carry",
  indexingCollapsed: "carry",
  keyboardProtocol: "carry",
  keyboardProtocolGeneration: "carry",
  keyBarOpen: "carry",
  kind: "carry",
  loading: "carry",
  mode: "carry",
  openedEmpty: "carry",
  outlineOpen: "carry",
  outlineWidth: "carry",
  path: "carry",
  pendingGlobalName: "carry",
  pendingPrompt: "carry",
  pendingSelectId: "carry",
  profile: "carry",
  queueDepth: "carry",
  programStatus: "carry",
  scaleMode: "carry",
  target: "carry",
  terminalProgram: "carry",
  tmuxConsent: "carry",
  tmuxPane: "carry",
  tmuxHostGrid: "carry",
  secretMasking: "carry",
  secretMaskingFailed: "carry",
  readMode: "carry",
  refusedUnwritten: "carry",
  unresolvedLivePush: "carry",
  unresolvedLiveSave: "carry",
  viewOnly: "carry",
  richPromptCaret: "carry",
  richPromptDraftPath: "carry",
  richPromptHeight: "carry",
  saveError: "carry",
  saved: "carry",
  savedMtime: "carry",
  savedMtimeNs: "carry",
  scroll: "carry",
  seedInput: "carry",
  selected: "carry",
  selectedNodeId: "carry",
  selectedNodeLabel: "carry",
  selectedPaths: "carry",
  directory: "carry",
  browserSort: "carry",
  browserDescending: "carry",
  showWorkspace: "carry",
  slidePreview: "carry",
  spawnCommand: "carry",
  spawnEnv: "carry",
  styleToolbarOpen: "carry",
  submitAgent: "carry",
  syntaxHighlight: "carry",
  // A move, a reorder and Hybrid Nav are the same life of the tab; a reopen
  // mints a new one in `tabForReopen`.
  tabLifetimeId: "carry",
  teamWorkPending: "carry",
  terminalActivity: "carry",
  terminalActivityPulsing: "carry",
  terminalEnvNamePromptDismissed: "carry",
  terminalEnvPromptDismissedFor: "carry",
  terminalEnvTabGroup: "carry",
  terminalEnvTabName: "carry",
  terminalMetadataDraft: "carry",
  terminalMetadataError: "carry",
  terminalMetadataPending: "carry",
  terminalSessionId: "carry",
  title: "carry",
  // Dropped on purpose, each for its own reason. A clone is also the reopen
  // record, and `tabForReopen` clears neither of these, so carrying the
  // find state would restore a bar holding a match
  // list scanned against a document that has moved on; the next
  // `app.find.open` rebuilds it. The caret command is a one-shot the
  // mounting editor latches and consumes. A running load re-resolves its tab
  // from the layout on every chunk and writes the progress itself, and aborts
  // when that lookup misses, so a carried number is either about to be
  // overwritten or frozen for good.
  find: "drop",
  caretCommand: "drop",
  loadProgress: "drop",
};

const TAB_CLONE_DROPPED_FIELDS: readonly TabFieldName[] = (
  Object.entries(TAB_CLONE_DECISIONS) as [TabFieldName, "carry" | "drop"][]
)
  .filter(([, decision]) => decision === "drop")
  .map(([field]) => field);

/// Plain-data copy of a tab. The deep proxy that wraps `Tab` array elements
/// doesn't survive splice + insert cleanly across panes, so the clone is a
/// fresh object.
///
/// Everything is carried except the fields marked `drop` above. The containers
/// a tab holds directly are copied, so a clone held elsewhere (the reopen
/// record, a Hybrid Nav draft) does not share them with the live tab. The copy
/// stops there: a container nested inside one of those, such as the team
/// config's `realEstate.slots` and `realEstate.grid`, is still shared. That is
/// safe only because the team dialog replaces `realEstate` wholesale on every
/// edit instead of mutating it in place.
///
/// `keyboardProtocol` is the deliberate exception. The terminal's key handlers
/// capture that object at mount and the running program's negotiation is
/// written into it, while every reader takes `tab.keyboardProtocol` from the
/// tab the layout holds. A by-value copy puts the writer and the readers on
/// different objects.
function cloneTab(src: Tab): Tab {
  const clone = { ...src };
  for (const field of TAB_CLONE_DROPPED_FIELDS) {
    delete (clone as Record<string, unknown>)[field];
  }
  if (clone.kind === "terminal") {
    clone.broadcastTargetIds = [...clone.broadcastTargetIds];
    if (clone.programStatus) {
      clone.programStatus = { ...clone.programStatus, records: clone.programStatus.records.map((record) => ({ ...record })) };
    }
    if (clone.terminalProgram) clone.terminalProgram = { ...clone.terminalProgram };
    if (clone.tmuxHostGrid) clone.tmuxHostGrid = { ...clone.tmuxHostGrid };
    if (clone.tmuxConsent) {
      clone.tmuxConsent = {
        ...clone.tmuxConsent,
        ...(clone.tmuxConsent.question ? { question: { ...clone.tmuxConsent.question } } : {}),
      };
    }
    if (clone.tmuxPane) clone.tmuxPane = { ...clone.tmuxPane };
    if (clone.terminalMetadataDraft) {
      clone.terminalMetadataDraft = { ...clone.terminalMetadataDraft };
    }
    if (clone.terminalMetadataPending) {
      clone.terminalMetadataPending = { ...clone.terminalMetadataPending };
    }
    if (clone.spawnEnv) clone.spawnEnv = { ...clone.spawnEnv };
    if (clone.pendingPrompt) clone.pendingPrompt = { ...clone.pendingPrompt };
    if (clone.richPromptCaret) {
      clone.richPromptCaret = { ...clone.richPromptCaret };
    }
    if (clone.teamWorkPending) {
      clone.teamWorkPending = {
        ...clone.teamWorkPending,
        members: clone.teamWorkPending.members.map((m) => ({ ...m })),
        realEstate: { ...clone.teamWorkPending.realEstate },
      };
    }
    return clone;
  }
  if (clone.kind === "graph") {
    clone.expanded = { ...clone.expanded };
    clone.filters = { ...clone.filters };
    return clone;
  }
  if (clone.kind === "browser") {
    if (clone.selectedPaths) clone.selectedPaths = [...clone.selectedPaths];
    if (clone.expanded) clone.expanded = [...clone.expanded];
    return clone;
  }
  if (clone.kind === "dashboard") {
    if (clone.disabledSlots) clone.disabledSlots = [...clone.disabledSlots];
    if (clone.indexingCollapsed) clone.indexingCollapsed = [...clone.indexingCollapsed];
    if (clone.indexingExpanded) clone.indexingExpanded = [...clone.indexingExpanded];
    return clone;
  }
  if (clone.kind === "extension") return clone;
  if (clone.kind === "vnc") {
    clone.target = { ...clone.target };
    return clone;
  }
  if (clone.fileMissing) clone.fileMissing = { ...clone.fileMissing };
  if (clone.slidePreview) clone.slidePreview = { ...clone.slidePreview };
  if (clone.caret) clone.caret = { ...clone.caret };
  if (clone.doc) clone.doc = { ...clone.doc };
  return clone;
}

function cloneNode(src: Node, place: (tab: Tab) => Tab): Node {
  if (src.kind === "split") {
    return {
      kind: "split",
      id: src.id,
      direction: src.direction,
      a: src.a,
      b: src.b,
      ratio: src.ratio,
    };
  }
  return {
    kind: "leaf",
    id: src.id,
    tabs: src.tabs.map((tab) => place(tab)),
    activeTabId: src.activeTabId,
    ...(src.bTabs ? { bTabs: src.bTabs.map((tab) => place(tab)) } : {}),
    ...(src.bActiveTabId !== undefined ? { bActiveTabId: src.bActiveTabId } : {}),
    ...(src.side ? { side: src.side } : {}),
    ...(src.theme ? { theme: src.theme } : {}),
  };
}

/// A copy of a layout's panes and splits, each tab placed by `place`.
function cloneLayoutState(src: LayoutState, place: (tab: Tab) => Tab): LayoutState {
  const nodes: Record<string, Node> = {};
  for (const [id, node] of Object.entries(src.nodes)) {
    nodes[id] = cloneNode(node, place);
  }
  return {
    rootId: src.rootId,
    nodes,
    activePaneId: src.activePaneId,
    focusColor: src.focusColor,
  } as LayoutState;
}

function flushLayoutEdits(src: LayoutState): void {
  for (const node of Object.values(src.nodes)) {
    if (node.kind === "leaf") flushTabEdits(allPaneTabs(node));
  }
}

export function enterPaneMode(): void {
  if (paneMode.active) return;
  flushLayoutEdits(layout);
  paneMode.draft = cloneLayoutState(layout, draftTab);
  paneModeEntryTabs = layoutTabIds();
  paneMode.active = true;
  paneMode.spawnIntent = null;
  paneMode.stale = false;
  paneMode.entryLayout = serializeLayout({ terminalSessions: true });
  paneMode.pendingRemoteLayout = null;
  paneMode.stagedDraftEditors = [];
  paneMode.tmux = tmuxPaneTabs().length > 0 ? { splits: [], resized: [] } : null;
  notifyPaneModeSettled();
}

// Hybrid Nav's draft places tabs. It copies none of a file tab.
//
// A file tab is one object whichever tree shows it. The layout holds it, the draft's panes hold that same object, and the commit puts it where the draft placed it. Everything that writes a tab's text or the base that text descends from (an editor, a hub, a drawing's session, a load's install, a resolution's answer, a save's answer, a rename) resolves the tab through the layout and writes that object, and the editor the mode keeps mounted was handed it too. So the text and its base are in one place for the whole mode, no writer chooses between two copies, and nothing is carried from one to the other when the mode ends: Escape drops the draft's placement and Enter applies it, and the tab is as its writers left it either way.
//
// Three things keep it so. The draft is built with the layout's own file
// tabs (`draftTab`). A move in the layout, which puts a copy in the tab's
// new place, hands the draft that copy in the place of the object it held
// (`draftFollowsMove`), and a move inside the draft moves the object. And the
// commit resolves each file tab by id to the object the layout holds
// (`committedTab`), so even a draft left with an object of its own could not
// put it in the layout. A tab of any other kind is the draft's own copy, as
// a terminal's staged name must be until the commit.

/// What the draft holds for a tab of the layout: the tab itself where it is
/// a file tab, a copy otherwise.
function draftTab(tab: Tab): Tab {
  return tab.kind === "file" ? tab : cloneTab(tab);
}

/// What the committed layout holds for a tab the draft placed: the object
/// the layout holds for a file tab, whatever the draft holds for it, and a
/// copy of the draft's otherwise.
function committedTab(tab: Tab): Tab {
  return tab.kind === "file" ? liveFileTabById(tab.id) ?? tab : cloneTab(tab);
}

/// A move within the layout put a copy of `moved` in the tab's new place. A
/// draft that is up holds the layout's file tabs, so it takes the object the
/// layout holds now where it held the one the move replaced. That object is
/// read back from the layout: a tree's state wraps what is put in it, and a
/// copy handed to both trees would be wrapped apart, one text read two ways.
function draftFollowsMove(moved: Tab): void {
  const draft = paneMode.active ? paneMode.draft : null;
  if (moved.kind !== "file" || !draft) return;
  const held = liveFileTabById(moved.id);
  if (!held) return;
  for (const node of Object.values(draft.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tabs of [node.tabs, node.bTabs]) {
      const at = tabs?.findIndex((t) => t.kind === "file" && t.id === moved.id) ?? -1;
      if (tabs && at >= 0 && tabs[at] !== held) tabs[at] = held;
    }
  }
}

/// A close took file tab `tabId` out of the layout. A draft that is up holds
/// the layout's file tabs, so it lets go of this one too: its pane stops
/// drawing the tab and the tab's editor is unmounted, as a close outside the
/// mode unmounts it. Left in the draft, the tab would keep an editor mounted
/// over text the person closed, and a swap would mount that editor anew.
function draftLetsGoOfClosedFileTab(tabId: string): void {
  const draft = paneMode.active ? paneMode.draft : null;
  if (!draft) return;
  for (const node of Object.values(draft.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (found?.tab.kind !== "file") continue;
    found.tabs.splice(found.index, 1);
    if (paneActiveTabId(node, found.side) === tabId) {
      setPaneActiveTabId(node, found.tabs[Math.max(0, found.index - 1)]?.id ?? null, found.side);
    }
  }
}

/// The ids of the tabs the layout held when the mode was entered, of every
/// kind. The draft places exactly these and what it stages, so a layout that
/// has since gained or lost one (a close, a terminal that ended, a move to
/// another window, a tab opened from outside the mode) is not the layout the
/// draft arranged: the commit would put back a tab that was closed, a
/// terminal with its session gone, or drop one that was opened, so the
/// draft is stale and only Escape ends the mode. A tab the draft staged is
/// in no pane of the layout before the commit, so it is never counted here.
let paneModeEntryTabs = new Set<string>();

function layoutTabIds(): Set<string> {
  const ids = new Set<string>();
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) ids.add(t.id);
  }
  return ids;
}

function layoutTabsMoved(): boolean {
  const now = layoutTabIds();
  if (now.size !== paneModeEntryTabs.size) return true;
  for (const id of now) if (!paneModeEntryTabs.has(id)) return true;
  return false;
}

/// What sealing `draft` changes, for the close barrier: each pane the live
/// layout or the draft holds alone, or whose tabs, shown side or place under
/// its parent split differ between the two, the pane a staged spawn lands in,
/// and the lifetimes of the file tabs those panes hold in either. A ratio is
/// sizing and changes no pane.
function paneModeTouch(draft: LayoutState): { panes: string[]; lifetimes: string[] } {
  const shapes = (state: LayoutState): Map<string, string> => {
    const parents = new Map<string, string>();
    for (const node of Object.values(state.nodes)) {
      if (node.kind !== "split") continue;
      parents.set(node.a, `${node.id}/a/${node.direction}`);
      parents.set(node.b, `${node.id}/b/${node.direction}`);
    }
    const out = new Map<string, string>();
    for (const node of Object.values(state.nodes)) {
      if (node.kind !== "leaf") continue;
      const ids = (tabs: readonly Tab[] | undefined) => (tabs ?? []).map((t) => t.id);
      out.set(node.id, JSON.stringify([parents.get(node.id) ?? "", paneSide(node), ids(node.tabs), ids(node.bTabs)]));
    }
    return out;
  };
  const live = shapes(layout);
  const staged = shapes(draft);
  const panes = new Set<string>();
  for (const id of new Set([...live.keys(), ...staged.keys()])) {
    if (live.get(id) !== staged.get(id)) panes.add(id);
  }
  if (paneMode.spawnIntent) panes.add(draft.activePaneId);
  const lifetimes: string[] = [];
  for (const state of [layout, draft]) {
    for (const id of panes) {
      const node = state.nodes[id];
      if (node?.kind !== "leaf") continue;
      for (const t of allPaneTabs(node)) if (t.kind === "file") lifetimes.push(t.tabLifetimeId);
    }
  }
  return { panes: [...panes], lifetimes };
}

/// Seal the draft. In a tmux window the live tree stays tmux's: the caller
/// sends what the draft staged (`paneMode.tmux`, read before this call) and
/// tmux's next layout shows it, so only the focus moves, to the draft's pane
/// when tmux still shows it. A draft whose layout gained or lost a tab
/// during the mode is stale and is not sealed.
///
/// A draft that is not sealed stays up, stale, until Escape, so the mode
/// still being up after this call says the commit was refused. What a caller
/// does after a commit (create the files of staged editors, save the
/// session, toggle a dock) it does only where the mode has ended.
///
/// While a close holds the close barrier over the whole page, or over a pane
/// or a tab the commit would change (`paneModeTouch`), the commit is refused
/// too: the draft stays up as it was, not stale, and Escape still ends it.
export function commitPaneMode(): void {
  if (!paneMode.active || !paneMode.draft || paneMode.stale) return;
  if (closeBarrierRefuses(paneModeTouch(paneMode.draft))) return;
  if (paneMode.tmux) {
    if (layout.nodes[paneMode.draft.activePaneId]?.kind === "leaf") {
      layout.activePaneId = paneMode.draft.activePaneId;
    }
  } else {
    if (layoutTabsMoved()) {
      markPaneModeStale();
      return;
    }
    // Apply any staged spawn intent into the draft before sealing so the
    // new tab lands as part of the same transaction. Callers that prime
    // side effects for a staged spawn (e.g. `revealAndSelect` for a
    // browser intent) should peek `paneMode.spawnIntent` before calling.
    if (paneMode.spawnIntent) {
      const { kind, ctx } = paneMode.spawnIntent;
      if (kind === "terminal") paneModeOpenTerminal(ctx);
      else if (kind === "browser") paneModeOpenBrowser(ctx);
      else if (kind === "graph") paneModeOpenGraph(ctx);
      else if (kind === "dashboard") paneModeOpenDashboard();
    }
    flushLayoutEdits(paneMode.draft);
    const next = cloneLayoutState(paneMode.draft, committedTab);
    layout.rootId = next.rootId;
    layout.nodes = next.nodes;
    layout.activePaneId = next.activePaneId;
  }
  paneMode.active = false;
  paneMode.draft = null;
  paneMode.spawnIntent = null;
  paneMode.stale = false;
  paneMode.entryLayout = null;
  paneMode.pendingRemoteLayout = null;
  paneMode.stagedDraftEditors = [];
  paneMode.tmux = null;
  notifyPaneModeSettled();
}

/// Drop the draft and keep the layout.
export function cancelPaneMode(): void {
  killStagedTerminalSessions();
  const pendingRemoteLayout = paneMode.pendingRemoteLayout;
  paneMode.active = false;
  paneMode.draft = null;
  paneMode.spawnIntent = null;
  paneMode.stale = false;
  paneMode.entryLayout = null;
  paneMode.pendingRemoteLayout = null;
  paneMode.stagedDraftEditors = [];
  paneMode.tmux = null;
  notifyPaneModeSettled(pendingRemoteLayout);
}

/// Kill the PTYs of terminals that exist ONLY in the draft. Staged
/// panes RENDER, so a staged terminal's component mounts for real and
/// spawns a shell (in terminal-only windows every staged split gets
/// one automatically); just dropping the draft on Esc orphaned that
/// shell in the registry until idle-prune. Run each staged terminal's
/// registered close sink -- the same explicit-close path `closeTab`
/// uses (kills the session, discards the Rich Prompt draft) -- BEFORE
/// the draft stops rendering, while the components and their sinks are
/// still mounted. Committed tabs share ids with the live layout and
/// are never staged, so moves/clones are naturally excluded.
function killStagedTerminalSessions(): void {
  const draft = paneMode.draft;
  if (!paneMode.active || !draft) return;
  const staged = paneModeStagedTabIds();
  if (staged.size === 0) return;
  for (const node of Object.values(draft.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "terminal" && staged.has(t.id)) {
        void runTerminalCloseSink(t);
      }
    }
  }
}

type Direction = "left" | "right" | "up" | "down";

function draftLayout(): LayoutState | null {
  return paneMode.active && !paneMode.stale ? paneMode.draft : null;
}

/// The draft for an edit only chan's own panes take: a staged tab or a tile
/// swap. None in a tmux window, whose panes show tmux's panes alone and are
/// placed by tmux.
function ownDraftLayout(): LayoutState | null {
  return paneMode.tmux ? null : draftLayout();
}

function parentOf(state: LayoutState, childId: string): SplitNode | null {
  for (const node of Object.values(state.nodes)) {
    if (node.kind === "split" && (node.a === childId || node.b === childId)) {
      return node;
    }
  }
  return null;
}

function containsLeaf(state: LayoutState, nodeId: string, leafId: string): boolean {
  const node = state.nodes[nodeId];
  if (!node) return false;
  if (node.kind === "leaf") return node.id === leafId;
  return containsLeaf(state, node.a, leafId) || containsLeaf(state, node.b, leafId);
}

function extremeLeaf(state: LayoutState, nodeId: string, direction: Direction): string | null {
  const node = state.nodes[nodeId];
  if (!node) return null;
  if (node.kind === "leaf") return node.id;
  if (direction === "left") return extremeLeaf(state, node.b, direction);
  if (direction === "right") return extremeLeaf(state, node.a, direction);
  if (direction === "up") return extremeLeaf(state, node.b, direction);
  return extremeLeaf(state, node.a, direction);
}

function neighbourLeaf(state: LayoutState, leafId: string, direction: Direction): string | null {
  const wantAxis: SplitNode["direction"] =
    direction === "left" || direction === "right" ? "row" : "column";
  let current = leafId;
  let parent = parentOf(state, current);
  while (parent) {
    const inA = containsLeaf(state, parent.a, leafId);
    if (parent.direction === wantAxis) {
      if ((direction === "left" || direction === "up") && !inA) {
        return extremeLeaf(state, parent.a, direction);
      }
      if ((direction === "right" || direction === "down") && inA) {
        return extremeLeaf(state, parent.b, direction);
      }
    }
    current = parent.id;
    parent = parentOf(state, current);
  }
  return null;
}

export function paneModeMoveFocus(direction: Direction): void {
  const draft = draftLayout();
  if (!draft) return;
  const next = neighbourLeaf(draft, draft.activePaneId, direction);
  if (next) draft.activePaneId = next;
}

export function paneModeSwap(direction: Direction): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const nextId = neighbourLeaf(draft, draft.activePaneId, direction);
  if (!nextId) return;
  paneModeSwapWith(draft.activePaneId, nextId);
}

/// Swap two arbitrary panes' contents by id. The directional
/// `paneModeSwap` reduces to this once the neighbour resolves. Focus
/// follows the content that held it.
export function paneModeSwapWith(sourceId: string, targetId: string): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  swapPaneContentsIn(draft, sourceId, targetId);
}

function swapPaneContentsIn(
  state: LayoutState,
  sourcePaneId: string,
  otherPaneId: string,
): boolean {
  if (sourcePaneId === otherPaneId) return false;
  const a = state.nodes[sourcePaneId];
  const b = state.nodes[otherPaneId];
  if (!a || a.kind !== "leaf" || !b || b.kind !== "leaf") return false;
  const aTabs = a.tabs;
  const aActive = a.activeTabId;
  const aBTabs = a.bTabs;
  const aBActive = a.bActiveTabId;
  const aSide = a.side;
  const aTheme = a.theme;
  a.tabs = b.tabs;
  a.activeTabId = b.activeTabId;
  a.bTabs = b.bTabs;
  a.bActiveTabId = b.bActiveTabId;
  a.side = b.side;
  a.theme = b.theme;
  b.tabs = aTabs;
  b.activeTabId = aActive;
  b.bTabs = aBTabs;
  b.bActiveTabId = aBActive;
  b.side = aSide;
  b.theme = aTheme;
  if (state.activePaneId === a.id) state.activePaneId = b.id;
  else if (state.activePaneId === b.id) state.activePaneId = a.id;
  // Both panes had their content swapped, so both should
  // wobble so the user's eye tracks where their content
  // landed and which slot now holds whatever was displaced.
  requestPaneWobble(a.id);
  requestPaneWobble(b.id);
  return true;
}

/// The split whose divider a step moves for the pane `leafId` along `axis`:
/// the nearest one that holds the pane and is laid out on that axis. `state`
/// is the live layout or Hybrid Nav's draft.
export function dividerSplit(
  state: LayoutState,
  leafId: string,
  axis: SplitNode["direction"],
): SplitNode | null {
  let current = leafId;
  let parent = parentOf(state, current);
  while (parent) {
    if (parent.direction === axis) return parent;
    current = parent.id;
    parent = parentOf(state, current);
  }
  return null;
}

/// The share of a split one step moves its divider by.
const DIVIDER_STEP = 0.02;
/// The share a pane keeps at either end of its split, so its divider stays
/// within reach of a pointer.
const DIVIDER_MARGIN = 0.05;

/// Move `split`'s divider to `ratio`, the share of the split its left or top
/// child takes, held within the share a pane keeps. A drag, a Hybrid Nav
/// resize key and a divider command all move a divider through here, so they
/// stop at one bound. `tmuxOwned` lifts the bound for a split of a tmux
/// window: tmux holds a pane to its own minimum, and its next layout shows
/// where the divider landed.
export function moveDivider(split: SplitNode, ratio: number, tmuxOwned = false): void {
  const margin = tmuxOwned ? 0 : DIVIDER_MARGIN;
  split.ratio = Math.max(margin, Math.min(1 - margin, ratio));
}

/// Move `split`'s divider one step: toward the right or the bottom when
/// `forward`, toward the left or the top otherwise, whichever side of the
/// split the focused pane sits on.
export function stepDivider(split: SplitNode, forward: boolean, tmuxOwned = false): void {
  moveDivider(split, split.ratio + (forward ? DIVIDER_STEP : -DIVIDER_STEP), tmuxOwned);
}

/// Hybrid Nav resize: one step of the focused pane's divider along `axis`,
/// staged in the mode's draft. A bracket moves the divider the way it points.
export function paneModeResize(axis: SplitNode["direction"], positive: boolean): void {
  const draft = draftLayout();
  if (!draft) return;
  const split = dividerSplit(draft, draft.activePaneId, axis);
  if (!split || !noteTmuxResize(split)) return;
  stepDivider(split, positive, paneMode.tmux !== null);
}

export function paneModeEqualize(): void {
  const draft = draftLayout();
  if (!draft) return;
  const split = parentOf(draft, draft.activePaneId);
  if (split && !noteTmuxResize(split)) return;
  equalizePaneIn(draft, draft.activePaneId);
}

/// Whether the draft may move `split`'s divider. tmux shows only the splits
/// the live tree has, so in a tmux window a split staged in the same
/// transaction keeps the half tmux gives its new pane.
export function paneModeMayResize(split: SplitNode): boolean {
  return !paneMode.tmux || layout.nodes[split.id]?.kind === "split";
}

/// Whether the draft may move `split`'s divider, noting the move for a tmux
/// window's commit.
export function noteTmuxResize(split: SplitNode): boolean {
  if (!paneModeMayResize(split)) return false;
  const tmux = paneMode.tmux;
  if (tmux && !tmux.resized.includes(split.id)) tmux.resized.push(split.id);
  return true;
}

function equalizePaneIn(state: LayoutState, paneId: string): boolean {
  const node = state.nodes[paneId];
  if (!node || node.kind !== "leaf") return false;
  const split = parentOf(state, paneId);
  if (split) split.ratio = 0.5;
  return true;
}

/// Insert `newPane` next to `originalId` inside a layout state. Same
/// shape as the live-layout `insertSiblingPane` helper, but operates
/// on any LayoutState so it works for the Hybrid Nav draft.
function insertSiblingPaneIn(
  state: LayoutState,
  originalId: string,
  newPane: LeafNode,
  direction: SplitNode["direction"],
  placement: "before" | "after",
): void {
  const original = state.nodes[originalId];
  if (!original || original.kind !== "leaf") return;
  const entries = Object.values(state.nodes);
  const parent = entries.find(
    (n): n is SplitNode =>
      n.kind === "split" && (n.a === original.id || n.b === original.id),
  );
  const split: SplitNode = {
    kind: "split",
    id: id("split"),
    direction,
    a: placement === "before" ? newPane.id : original.id,
    b: placement === "before" ? original.id : newPane.id,
    ratio: 0.5,
  };
  state.nodes[newPane.id] = newPane;
  state.nodes[split.id] = split;
  if (parent) {
    if (parent.a === original.id) parent.a = split.id;
    else parent.b = split.id;
  } else {
    state.rootId = split.id;
  }
}

/// Hybrid Nav `/` and `?` keybinds. Splits the focused pane in the
/// draft tree only; Enter seals the split and any tabs spawned during
/// the mode, Esc rolls everything back. Structural actions are
/// constrained to right + down. In a tmux window the split is staged for
/// tmux, so only a pane tmux shows can be split: a pane staged in the same
/// transaction has no tmux pane yet.
export function paneModeSplit(direction: "row" | "column"): void {
  const draft = draftLayout();
  if (!draft) return;
  const original = draft.nodes[draft.activePaneId];
  if (!original || original.kind !== "leaf") return;
  if (paneMode.tmux) {
    const tab = activeTabInPane(original);
    if (tab?.kind !== "terminal" || !tab.tmuxPane || !tab.terminalSessionId) return;
    paneMode.tmux.splits.push({
      sessionId: tab.terminalSessionId,
      pane: tab.tmuxPane.pane,
      horizontal: direction === "row",
    });
  }
  const newPane: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [],
    activeTabId: null,
  };
  insertSiblingPaneIn(draft, original.id, newPane, direction, "after");
  draft.activePaneId = newPane.id;
  // A window with no workspace never sits on an empty pane: there is no
  // welcome surface to fill it, so a split lands a terminal. In a tmux
  // window the empty pane stands for the one tmux adds on the commit.
  if (!windowCaps.workspace) paneModeOpenTerminal();
}

/// Context for a Hybrid Nav spawn key. The in-mode spawn handlers
/// resolve the focused tab into this shape before calling the spawn
/// helpers, so a new terminal lands on the source file's parent
/// directory and a new Graph tab can scope to (and pre-select) the
/// source node.
///
/// `dir` is the directory the spawn anchors to (terminal cwd, new-file
/// parent, graph dir-scope, file-browser fallback). `""` means root.
///
/// `file` is the file the source tab points at, when applicable.
/// File-Browser and Graph spawns prefer it for "select this exact node";
/// terminal / new-file always fall back to `dir`.
export type SpawnContext = {
  dir: string;
  file?: string;
};

/// Hybrid Nav `t`. Spawn a new terminal tab inside the draft's focused
/// pane. The draft renders, so the staged tab mounts and starts its shell at
/// once; an Esc rollback kills it (`killStagedTerminalSessions`).
export function paneModeOpenTerminal(ctx?: SpawnContext): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const cwd = ctx?.dir?.trim();
  const tab: TerminalTab = {
    kind: "terminal",
    id: id("term"),
    title: nextTerminalTitle(draft),
    createdAt: Date.now(),
    broadcastEnabled: false,
    broadcastTargetIds: [],
    terminalSessionId: undefined,
    controlledTerminal: undefined,
    cwd: cwd || undefined,
    seedInput: undefined,
  };
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
  // Number from the per-tenant counter (see applyGlobalTerminalName). A
  // pane-mode spawn never carries an explicit title, so every split-spawn is
  // server-numbered; the name resolves in `connect()` before the WS opens.
  tab.pendingGlobalName = true;
}

/// Hybrid Nav `o`. Spawn a fresh File Browser tab inside the draft's
/// focused pane. Every press is a new tab so the user can pile up
/// multiple browser views. When `ctx` carries a file or dir, the
/// inspector opens so the auto-selected node lands with its info pane
/// already visible.
export function paneModeOpenBrowser(ctx?: SpawnContext): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const hasCtx = !!(ctx?.file || ctx?.dir);
  const tab: BrowserTab = {
    kind: "browser",
    id: id("browser"),
    title: "Files",
    inspectorOpen: hasCtx ? true : defaultBrowserInspectorOpen(),
  };
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
}

/// Hybrid Nav `g` / `m`. Spawn a fresh Graph tab inside the draft's focused
/// pane. Same no-dedup semantic as `paneModeOpenBrowser`. When `ctx`
/// carries a file or dir, scope the new tab to that node and pre-select
/// it; GraphPanel pops the inspector on `pendingSelectId`.
export function paneModeOpenGraph(ctx?: SpawnContext): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  // The graph, on the context's node: a file selected, a directory
  // selected and opened, or the workspace's own node.
  const tab: GraphTab = {
    kind: "graph",
    id: id("graph"),
    title: GRAPH_TAB_TITLE,
    depth: 1,
    expanded: ctx?.file ? { "": true } : openedForPath(ctx?.dir ?? ""),
    filters: { ...DEFAULT_GRAPH_FILTERS },
    inspectorOpen: false,
    pendingSelectId: ctx?.file ?? ctx?.dir ?? "",
  };
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
}

/// A new Dashboard tab, for the live layout and for Hybrid Nav's draft. It
/// opens on the slide `opts` names when this window has that slide, and on
/// Metrics otherwise.
function newDashboardTab(opts?: OpenDashboardOptions): DashboardTab {
  const tab: DashboardTab = {
    kind: "dashboard",
    id: id("dashboard"),
    title: "Dashboard",
  };
  tab.carouselSlide = opts?.slide !== undefined && dashboardSlotAvailable(opts.slide)
    ? opts.slide : DASHBOARD_METRICS_SLIDE;
  if (opts?.autoRotate !== undefined) tab.autoRotate = opts.autoRotate;
  return tab;
}

export function paneModeOpenDashboard(opts?: OpenDashboardOptions): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const tab = newDashboardTab(opts);
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
}

/// Carousel slide id of the Search / Indexing graph. Matches the
/// indexing poll's `slideIndex` gate in EmptyPaneCarousel and the slot's
/// place in `DASHBOARD_SLOT_LABELS` (0 Workspace, 1 Search, 2 About,
/// 3 Metrics).
export const DASHBOARD_SEARCH_SLIDE = 1;

/// Optional overrides applied to a freshly-spawned Dashboard tab: pre-select
/// a carousel slide and/or start with auto-rotation off. Shared by the
/// `cs dashboard` server command and the indexing-pill shortcut.
export interface OpenDashboardOptions {
  focus?: boolean;
  slide?: number;
  autoRotate?: boolean;
  side?: PaneSide;
}

/// Whether the pane shows a tmux pane, and so draws no tab strip: the pane
/// is tmux's and its one tab is tmux's pane. So is every pane while Hybrid
/// Nav stages a tmux window's layout.
export function paneShowsTmux(node: Node | undefined): boolean {
  if (paneMode.tmux !== null) return true;
  if (!node || node.kind !== "leaf") return false;
  return allPaneTabs(node).some((tab) => tab.kind === "terminal" && Boolean(tab.tmuxPane));
}

/// Spawn a Dashboard tab inside the named pane (live layout). Mirrors
/// the shape of `openTerminalInPane` + `openBrowserInActivePane`:
/// append and flip active. False, with nothing opened, when the pane id
/// doesn't resolve to a leaf or the pane shows a tmux pane: with no strip
/// there, the Dashboard would hide tmux's pane with no way back but the
/// tab shortcuts, and tmux has no window to hold anything but a terminal.
export function openDashboardInPane(
  paneId: string,
  opts?: OpenDashboardOptions,
): boolean {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf" || paneShowsTmux(node)) return false;
  const side = opts?.side ?? paneSide(node);
  const tabs = mutablePaneTabs(node, side);
  const tab = newDashboardTab(opts);
  tabs.push(tab);
  placeCreatedTab(node, side, tab.id, opts?.focus);
  return true;
}

export function openDashboardInActivePane(opts?: OpenDashboardOptions): boolean {
  return openDashboardInPane(layout.activePaneId, opts);
}

/// Open a new individual VNC client tab in `paneId`. Every call creates an
/// independent tab (never reusing an existing tab for the same target) so tabs
/// can be arranged and dragged independently. Refuses tmux panes, which draw no
/// tab strip.
export function openVncInPane(
  paneId: string,
  target: VncTarget,
  opts?: OpenVncOptions,
): VncTab | null {
  const valid = validateVncTarget(target);
  if (!valid) return null;
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf" || paneShowsTmux(node)) return null;
  const side = opts?.side ?? paneSide(node);
  const tab: VncTab = {
    kind: "vnc",
    id: id("vnc"),
    title: opts?.title?.trim() || vncTabShortLabel(valid),
    target: valid,
    scaleMode: opts?.scaleMode === "actual" ? "actual" : "fit",
    viewOnly: opts?.viewOnly === true,
    keyBarOpen: opts?.keyBarOpen ?? true,
  };
  mutablePaneTabs(node, side).push(tab);
  placeCreatedTab(node, side, tab.id, opts?.focus);
  return tab;
}

export function openVncInActivePane(
  target: VncTarget,
  opts?: OpenVncOptions,
): VncTab | null {
  return openVncInPane(layout.activePaneId, target, opts);
}

/// Open a local extension inside the named pane. The caller passes only stable
/// public metadata; ExtensionTab.svelte resolves the tokened URL from the live
/// in-memory catalog, so it tracks a catalog refresh.
export function openExtensionInPane(
  paneId: string,
  extensionId: string,
  title: string,
  side?: PaneSide,
): ExtensionTab | null {
  if (!/^[a-z0-9][a-z0-9_-]{0,63}$/.test(extensionId)) return null;
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  const targetSide = side ?? paneSide(node);
  const tab: ExtensionTab = {
    kind: "extension",
    id: id("extension"),
    title: title.trim() || extensionId,
    extensionId,
  };
  mutablePaneTabs(node, targetSide).push(tab);
  setPaneActiveTabId(node, tab.id, targetSide);
  node.side = targetSide;
  layout.activePaneId = node.id;
  return tab;
}

export function openExtensionInActivePane(
  extensionId: string,
  title: string,
): ExtensionTab | null {
  return openExtensionInPane(layout.activePaneId, extensionId, title);
}

/// Focus the existing singleton extension tab wherever it lives in this
/// window, or create it in the active pane. The extension catalog decides
/// singleton policy; persisted tabs remain credential-free either way.
export function openOrFocusExtension(
  extensionId: string,
  title: string,
  singleton: boolean,
): ExtensionTab | null {
  if (singleton) {
    for (const node of Object.values(layout.nodes)) {
      if (node.kind !== "leaf") continue;
      for (const side of ["a", "b"] as const) {
        const existing = paneTabs(node, side).find(
          (tab): tab is ExtensionTab =>
            tab.kind === "extension" && tab.extensionId === extensionId,
        );
        if (!existing) continue;
        setPaneActiveTabId(node, existing.id, side);
        node.side = side;
        layout.activePaneId = node.id;
        return existing;
      }
    }
  }
  return openExtensionInActivePane(extensionId, title);
}

/// Open a Dashboard tab focused on the Indexing (Search) slide with
/// auto-rotation paused. Target of clicking the indexing status pill: a user
/// watching the index build lands straight on the live graph, and it stays
/// there instead of rotating away.
export function openIndexingDashboard(): void {
  openDashboardInActivePane({
    slide: DASHBOARD_SEARCH_SLIDE,
    autoRotate: false,
  });
}

/// Stage a "new draft editor" intent onto the currently-focused pane.
/// Materialization is async (needs `api.createDraft()` to mint the
/// file), so the intent queues to commit-time. Multiple presses queue
/// multiple staged drafts, each targeting the pane focused at press
/// time.
export function paneModeStageDraftEditor(kind: PaneModeDraftEditorKind = "draft"): void {
  if (!paneMode.active || !paneMode.draft || paneMode.stale || paneMode.tmux) return;
  const paneId = paneMode.draft.activePaneId;
  const node = leafPaneFrom(paneMode.draft, paneId);
  paneMode.stagedDraftEditors.push({
    id: id("staged-editor"),
    paneId,
    side: node ? paneSide(node) : "a",
    kind,
  });
}

export function paneModeStageDiagramEditor(): void {
  paneModeStageDraftEditor("diagram");
}

export function paneModeStagedDraftEditorsFor(
  paneId: string,
  side: PaneSide,
): PaneModeStagedDraftEditor[] {
  if (!paneMode.active) return [];
  return paneMode.stagedDraftEditors.filter(
    (intent) => intent.paneId === paneId && intent.side === side,
  );
}

export function paneModeRemoveStagedDraftEditor(id: string): void {
  if (!paneMode.active || paneMode.stale) return;
  const index = paneMode.stagedDraftEditors.findIndex((intent) => intent.id === id);
  if (index >= 0) paneMode.stagedDraftEditors.splice(index, 1);
}

/// Return the set of tab ids that exist in the draft but not in the
/// live layout. Consumers (Pane.svelte's tab strip) render these as
/// dimmed "ghost rows" while pane mode is open. Derived fresh each
/// call; cheaper than a parallel index given the small tab count.
export function paneModeStagedTabIds(): Set<string> {
  if (!paneMode.active || !paneMode.draft) return new Set();
  const live = new Set<string>();
  for (const node of Object.values(layout.nodes)) {
    if (node.kind === "leaf") {
      for (const t of allPaneTabs(node)) live.add(t.id);
    }
  }
  const staged = new Set<string>();
  for (const node of Object.values(paneMode.draft.nodes)) {
    if (node.kind === "leaf") {
      for (const t of allPaneTabs(node)) {
        if (!live.has(t.id)) staged.add(t.id);
      }
    }
  }
  return staged;
}

/// Move a tab from one pane to another. If `toIndex` is omitted the tab
/// is appended. Source pane collapses if it becomes empty. A pane only
/// Hybrid Nav's draft has is no pane of the layout's, so a move from or to
/// one moves nothing.
export type MoveTabOptions = {
  fromSide?: PaneSide;
  toSide?: PaneSide;
  /// The close op this move is a step of, which the close barrier lets
  /// through (`closeBarrierRefuses`).
  byOp?: string;
};
export function moveTab(
  fromPaneId: string,
  tabId: string,
  toPaneId: string,
  toIndex?: number,
  opts: MoveTabOptions = {},
): void {
  const from = paneUnlessDraftOnly(fromPaneId);
  const to = paneUnlessDraftOnly(toPaneId);
  if (!from || !to) return;
  const found = findTabInPane(from, tabId, opts.fromSide);
  if (!found) return;
  if (closeBarrierRefuses(paneTouch([from.id, to.id], [found.tab]), opts.byOp)) return;
  const targetSide = opts.toSide ?? paneSide(to);
  if (fromPaneId === toPaneId && found.side === targetSide) {
    if (toIndex !== undefined) reorderTab(fromPaneId, tabId, toIndex, found.side, opts.byOp);
    return;
  }
  const targetTabs = mutablePaneTabs(to, targetSide);
  // The editor in the old place is torn down with the original, and what it
  // commits then lands on the original, so the copy takes its input first.
  flushTabEdits([found.tab]);
  // Pull a plain snapshot of the tab. The proxied element won't survive
  // splice + push cleanly across pane boundaries; copying its fields
  // sidesteps the question.
  const moved = cloneTab(found.tab);
  found.tabs.splice(found.index, 1);
  if (paneActiveTabId(from, found.side) === tabId) {
    setPaneActiveTabId(
      from,
      found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
      found.side,
    );
  }
  if (toIndex === undefined || toIndex >= targetTabs.length) {
    targetTabs.push(moved);
  } else {
    targetTabs.splice(Math.max(0, toIndex), 0, moved);
  }
  setPaneActiveTabId(to, moved.id, targetSide);
  to.side = targetSide;
  layout.activePaneId = to.id;
  if (!paneHasAnyTabs(from) && layout.rootId !== from.id) {
    collapseEmptyPane(from.id);
  }
  draftFollowsMove(moved);
}

export function selectTabInPane(paneId: string, tabId: string): void {
  const current = activeLayout();
  const p = leafPaneFrom(current, paneId);
  if (!p) return;
  const found = findTabInPane(p, tabId);
  if (!found) return;
  p.side = found.side;
  setPaneActiveTabId(p, tabId, found.side);
  current.activePaneId = p.id;
  bumpTabFocusPulse();
}

/// False, with nothing moved, while a close holds the close barrier over the
/// pane or the tab, unless the move is a step of that close (`byOp`).
export function moveActiveTabToSide(targetSide: PaneSide, byOp?: string): boolean {
  if (!panesHaveSides()) return false;
  const current = activeLayout();
  const p = activePane();
  const sourceSide = paneSide(p);
  if (sourceSide === targetSide) return false;
  const activeId = paneActiveTabId(p, sourceSide);
  if (!activeId) return false;
  const sourceTabs = mutablePaneTabs(p, sourceSide);
  const sourceIndex = sourceTabs.findIndex((tab) => tab.id === activeId);
  if (sourceIndex < 0) return false;
  if (closeBarrierRefuses(paneTouch([p.id], [sourceTabs[sourceIndex]!]), byOp)) return false;
  // The copy takes the board's input first, as in `reorderTab`.
  flushTabEdits([sourceTabs[sourceIndex]!]);
  // Hybrid Nav's draft holds the layout's own file tabs, so a move inside
  // the draft moves the object and copies nothing.
  const source = sourceTabs[sourceIndex]!;
  const moved = current !== layout && source.kind === "file" ? source : cloneTab(source);
  sourceTabs.splice(sourceIndex, 1);
  setPaneActiveTabId(
    p,
    sourceTabs[Math.max(0, sourceIndex - 1)]?.id ?? null,
    sourceSide,
  );
  const targetTabs = mutablePaneTabs(p, targetSide);
  targetTabs.push(moved);
  setPaneActiveTabId(p, moved.id, targetSide);
  p.side = targetSide;
  current.activePaneId = p.id;
  bumpTabFocusPulse();
  return true;
}

export type PaneDropEdge = "left" | "right" | "top" | "bottom";

/// Detach a tab into a new sibling pane at the requested edge of the
/// target leaf. This is the body-drop counterpart to `moveTab`:
/// tab-bar drops merge tab lists, body-edge drops split the target
/// pane and make the moved tab the new sibling content. Nothing moves while
/// a close holds the close barrier over either pane or the tab, unless the
/// move is a step of that close (`byOp`).
export function detachTabToPaneEdge(
  fromPaneId: string,
  tabId: string,
  targetPaneId: string,
  edge: PaneDropEdge,
  byOp?: string,
): void {
  const fromNode = layout.nodes[fromPaneId];
  const targetNode = layout.nodes[targetPaneId];
  if (!fromNode || fromNode.kind !== "leaf") return;
  if (!targetNode || targetNode.kind !== "leaf") return;

  const found = findTabInPane(fromNode, tabId);
  if (!found) return;
  if (fromPaneId === targetPaneId && allPaneTabs(fromNode).length <= 1) return;
  if (closeBarrierRefuses(paneTouch([fromNode.id, targetNode.id], [found.tab]), byOp)) return;

  // The editor in the old place is torn down with the original, and what it
  // commits then lands on the original, so the copy takes its input first.
  flushTabEdits([found.tab]);
  const moved = cloneTab(found.tab);
  found.tabs.splice(found.index, 1);
  if (paneActiveTabId(fromNode, found.side) === tabId) {
    setPaneActiveTabId(
      fromNode,
      found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
      found.side,
    );
  }
  if (!paneHasAnyTabs(fromNode) && fromNode.id !== targetNode.id && layout.rootId !== fromNode.id) {
    collapseEmptyPane(fromNode.id);
  }

  const target = layout.nodes[targetPaneId];
  if (!target || target.kind !== "leaf") return;
  const newPane: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [moved],
    activeTabId: moved.id,
  };
  const direction: SplitNode["direction"] =
    edge === "left" || edge === "right" ? "row" : "column";
  const placement: "before" | "after" =
    edge === "left" || edge === "top" ? "before" : "after";
  insertSiblingPane(target.id, newPane, direction, placement);
  layout.activePaneId = newPane.id;
  draftFollowsMove(moved);
}

function collapseEmptyPane(emptyId: string): void {
  // Find the parent split.
  const entries = Object.values(layout.nodes);
  const parent = entries.find(
    (n): n is SplitNode => n.kind === "split" && (n.a === emptyId || n.b === emptyId),
  );
  if (!parent) return;
  const siblingId = parent.a === emptyId ? parent.b : parent.a;
  const grand = entries.find(
    (n): n is SplitNode => n.kind === "split" && (n.a === parent.id || n.b === parent.id),
  );
  if (grand) {
    if (grand.a === parent.id) grand.a = siblingId;
    else grand.b = siblingId;
  } else {
    // parent is root.
    layout.rootId = siblingId;
  }
  delete layout.nodes[parent.id];
  delete layout.nodes[emptyId];
  // If the active pane was the emptied one, fall back to the sibling.
  if (layout.activePaneId === emptyId) layout.activePaneId = firstLeafId(siblingId);
  // Wobble the leaf that just absorbed the freed space so the
  // user has a visual anchor on where their attention should
  // land. If the sibling was a split, wobble its first leaf;
  // the rest of the subtree just inherits the new dimensions
  // without wobble (cheaper, and the focal point is enough).
  const absorber = firstLeafId(siblingId);
  if (absorber) requestPaneWobble(absorber);
}


/// Splits are uncapped. Kept as a function (rather than removing
/// every call site) because Pane.svelte and `splitActive` both go
/// through it; if a future surface needs a cap, this is the choke
/// point.
export function canSplit(): boolean {
  return true;
}

export function splitActive(direction: "row" | "column"): void {
  const paneId = splitPane(layout.activePaneId, direction, "after");
  // Terminal-only windows never have an empty pane: the new split pane (now
  // active) gets its own terminal.
  if (paneId && !windowCaps.workspace) openTerminalInActivePane({});
}

/// Materialize an R×C grid of panes starting from `startPaneId`.
/// Returns the pane IDs in row-major order (`cells[r * cols + c]`).
///
/// Strategy:
///   1. Build a top row of `cols` panes by splitting horizontally
///      from the starting pane `cols - 1` times. Each split adds a
///      pane to the RIGHT.
///   2. For each column-head, split vertically `rows - 1` times.
///      Each split adds a pane BELOW.
///
/// Side effect: `layout.activePaneId` ends on the bottom-right pane.
/// Callers that need focus on a specific pane restore it afterwards.
/// For `1×1` grids the helper short-circuits with `[startPaneId]`.
export function buildSplitGrid(
  startPaneId: string,
  rows: number,
  cols: number,
): string[] {
  if (rows <= 1 && cols <= 1) return [startPaneId];
  // Step 1: top row of column-heads.
  const columnHeads: string[] = [startPaneId];
  for (let c = 1; c < cols; c += 1) {
    splitPane(columnHeads[c - 1], "row", "after");
    columnHeads.push(layout.activePaneId);
  }
  // Step 2: build down each column to populate the rest of the
  // grid. `grid[r][c]` is the pane at row r, column c.
  const grid: string[][] = Array.from({ length: rows }, () =>
    Array<string>(cols).fill(""),
  );
  for (let c = 0; c < cols; c += 1) {
    grid[0][c] = columnHeads[c];
    for (let r = 1; r < rows; r += 1) {
      splitPane(grid[r - 1][c], "column", "after");
      grid[r][c] = layout.activePaneId;
    }
  }
  // Flatten row-major to match the dialog's slot ordering
  // (`TeamRealEstate.slots[i]` is cell i in row-major).
  const flat: string[] = [];
  for (let r = 0; r < rows; r += 1) {
    for (let c = 0; c < cols; c += 1) flat.push(grid[r][c]);
  }
  return flat;
}

export function splitPane(
  paneId: string,
  direction: "row" | "column",
  placement: "before" | "after" = "after",
  focus = true,
  byOp?: string,
): string | null {
  if (closeBarrierRefuses({ panes: [paneId] }, byOp)) return null;
  if (!canSplit()) return null;
  const original = layout.nodes[paneId];
  if (!original || original.kind !== "leaf") return null;
  const newPane: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [],
    activeTabId: null,
  };
  insertSiblingPane(original.id, newPane, direction, placement);
  if (focus) layout.activePaneId = newPane.id;
  requestPaneWobble(original.id);
  requestPaneWobble(newPane.id);
  return newPane.id;
}

function insertSiblingPane(
  originalId: string,
  newPane: LeafNode,
  direction: SplitNode["direction"],
  placement: "before" | "after",
): void {
  insertSiblingPaneIn(layout, originalId, newPane, direction, placement);
}

export function setActivePane(paneId: string): void {
  const current = activeLayout();
  if (current.nodes[paneId]?.kind !== "leaf") return;
  // Single-shot wobble cue on keyboard / click pane-switch, mirroring
  // the bounce already fired by split / close / pane-move. Only fire
  // when the active pane actually CHANGES so re-clicks on the same
  // pane (already-focused) stay quiet; otherwise the wobble would
  // re-trigger on every mousedown that lands on the focused pane.
  const previousActive = current.activePaneId;
  current.activePaneId = paneId;
  if (previousActive !== paneId) requestPaneWobble(paneId);
}

export function focusPane(paneId: string, side?: PaneSide): boolean {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return false;
  if (side) {
    node.side = side;
    const tabs = paneTabs(node, side);
    if (!paneActiveTabId(node, side) && tabs.length > 0) {
      setPaneActiveTabId(node, tabs[0]!.id, side);
    }
  }
  setActivePane(paneId);
  return true;
}

export function resizePane(paneId: string, delta: number): number | null {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  const split = parentOf(layout, paneId);
  if (!split) return 0.5;
  const grow = split.a === paneId ? delta : -delta;
  split.ratio = Math.min(0.9, Math.max(0.1, split.ratio + grow));
  return split.ratio;
}

export function equalizePane(paneId: string): boolean {
  return equalizePaneIn(layout, paneId);
}

export function swapPanes(sourcePaneId: string, otherPaneId: string): boolean {
  return swapPaneContentsIn(layout, sourcePaneId, otherPaneId);
}

/// Flip the pane between its A and B tab sides.
export function flipHybrid(paneId: string): void {
  if (!panesHaveSides()) return;
  const node = activeLayout().nodes[paneId];
  if (!node || node.kind !== "leaf") return;
  const next = oppositePaneSide(paneSide(node));
  node.side = next;
  const tabs = paneTabs(node, next);
  if (!paneActiveTabId(node, next) && tabs.length > 0) {
    setPaneActiveTabId(node, tabs[0]!.id, next);
  }
}

export function setMode(tab: Tab, mode: Mode): void {
  if (tab.kind !== "file") return;
  // A hub's tab is a text tab until a load says otherwise: a board would
  // hold the scene apart from the hub's text.
  if (mode === "canvas" && hubFor(tab.id) !== undefined) return;
  tab.mode = mode;
}

/// Flip the active pane's file tab between source and its rendered surface
/// (markdown → wysiwyg, JSON → pretty, CSV/TSV → table). Gated to files that
/// HAVE a rendered surface: plain text (.rs/.py/.toml/Makefile) has only source
/// mode, so the Mod+E chord is a NO-OP there instead of forcing an invalid
/// wysiwyg render. `defaultModeForPath` yields the rendered mode for renderable
/// files and "source" for source-only ones -- the same split FileEditorTab uses
/// for rendered/source mode controls (`hasRenderedMode` / `renderedModeForTab`).
/// Routed via the Mod+E chord and command launcher. Component-local mode buttons
/// call FileEditorTab's `doToggleMode`; both paths remap the caret across the
/// markdown source<->wysiwyg boundary (an image collapses to a single rendered
/// position, so the offset shifts) before flipping, so the caret lands on the
/// same logical spot. No-op when the active tab isn't a file tab.
export function toggleActiveFileTabMode(): void {
  const tab = activeFileTab();
  if (!tab) return;
  const rendered = defaultModeForPath(tab.path, tab.fileKind);
  if (rendered === "source") return;
  const next = tab.mode === "source" ? rendered : "source";
  // Caret remapping only applies to the markdown<->wysiwyg pair; pretty
  // (JSON) and table (CSV) reflow the text wholesale, so there is no
  // offset correspondence to preserve. A Wysiwyg tab renamed to a path whose
  // rendered surface is another still leaves Wysiwyg here, so its rendered
  // caret is mapped too.
  if (tab.caret && (rendered === "wysiwyg" || tab.mode === "wysiwyg")) {
    const mapped =
      next === "wysiwyg"
        ? renderedCaretForSourceCaret(tab.content, tab.caret)
        : sourceCaretForRenderedCaret(tab.content, tab.caret);
    setTabCaret(tab, mapped.from, mapped.to);
  }
  setMode(tab, next);
}

/// Tab-state mutators. These exist so child components (FileEditorTab
/// etc.) don't write tab.X = ... directly on a non-bindable prop - /// Svelte 5's ownership tracking warns about that pattern. Centralizing
/// the writes here also gives us one place to add side-effects
/// (persistence, telemetry) later.
export function setTabCaret(tab: FileTab, from: number, to: number): void {
  tab.caret = { from, to };
  // Persist the caret per file (debounced) so a later reopen lands here.
  // Skip while the file is still streaming: an editor mounted before its
  // text parks at {0,0}, and recording that would replace the file's
  // remembered caret with its start.
  if (!tab.loading) recordCaret(tab.path, from, to);
}
/// Imperatively command a mounted editor to (re)place its caret. A
/// kept-alive tab's editor snapshots `initialCaret` once and latches, so an
/// explicit reopen of an already-mounted tab can't move the caret through the
/// prop. Setting a fresh object here re-fires the FileEditorTab effect that
/// calls the editor's `resetCaret`, even when the position repeats. Sets
/// `caret` too so the position survives a later remount; the command itself is
/// transient and never serialized. It is the tab's newest caret request, so an
/// open still reading the tab's file leaves the caret to it.
export function issueCaretCommand(tab: FileTab, from: number, to: number): void {
  openCaretClaims.delete(tab.id);
  tab.caret = { from, to };
  tab.caretCommand = { from, to };
}
/// Clear a consumed caret command so a later remount of the same kept-alive
/// tab does not replay it. The consuming FileEditorTab effect calls this once
/// it has driven the editor.
export function clearTabCaretCommand(tab: FileTab): void {
  tab.caretCommand = undefined;
}
/// A graph tab's selection, as its panel reports a click: the node, and the
/// label the tab strip titles the tab with before the graph has loaded.
export function setGraphSelection(tab: GraphTab, id: string | null, label: string | null): void {
  tab.selectedNodeId = id;
  tab.selectedNodeLabel = label;
}
/// A graph tab's selection still waiting on the graph, as its panel hands a
/// restored or moved tab's selection to the path a reload restores it by.
export function setGraphPendingSelect(tab: GraphTab, id: string | null): void {
  tab.pendingSelectId = id;
}

/// Reads the depth a graph tab's panel shows for the selected node, or null
/// while the panel shows no tab.
type GraphDepthReader = () => number | null;

/// The readers of the mounted graph panels, by tab id. The depth is the
/// selected node's (levels opened below a directory, hops from any other
/// node) and only the panel can work it out, from the graph it has loaded.
/// The launcher's depth steps read through here while one of them is listed,
/// so the panel works nothing out for them the rest of the time. The record
/// is reactive: a row listed before its panel registered reads again once it
/// has, and a row whose panel is gone reads none.
const graphDepthReaders = $state<{ byTab: Record<string, GraphDepthReader> }>({ byTab: {} });

/// Registers the reader of the panel mounted on the graph tab `tabId`.
/// Returns the call that removes it, for the panel's teardown.
export function registerGraphDepthReader(tabId: string, read: GraphDepthReader): () => void {
  graphDepthReaders.byTab[tabId] = read;
  return () => {
    if (graphDepthReaders.byTab[tabId] === read) delete graphDepthReaders.byTab[tabId];
  };
}

/// The depth the panel of the graph tab `tab` shows now, or null for a tab
/// no panel shows. Read inside a derived or an effect, it follows the depth.
export function graphShownDepth(tab: GraphTab): number | null {
  return graphDepthReaders.byTab[tab.id]?.() ?? null;
}

/// The tab's buffer, as its editor or its board reports an edit.
export function setTabContent(tab: FileTab, content: string): void {
  tab.content = content;
  // A buffer back at the file's text has nothing unwritten.
  if (tab.refusedUnwritten && content === tab.saved) {
    tab.saveError = null;
    tab.refusedUnwritten = false;
  }
}
/// The person's own edit of the tab's whole text made outside its editor: a
/// command over the text ("Remove trailing whitespace"), a recovery copy's
/// Restore, a table cell. It reaches the editor as text applied from outside,
/// which the count of the person's edits leaves out (`noteLocalEdit`), so it
/// is counted here, and a Reload answered after it replaces none of it.
///
/// A tab a hub holds takes it through the hub instead, with its line ends
/// made "\n" as an editor makes them. Such a tab has no live session, the
/// one reader of `noteLocalEdit`'s count, so only its lifetime's count
/// (`bumpLocalEdit`) moves, and only when the write changes the hub's text:
/// the hub answers "applied" to a write of the text it holds. "refused"
/// means the hub turned it down, since it inserts text while a view
/// composes: nothing changed, and the caller keeps what it would have
/// replaced.
export function setTabContentByPerson(tab: FileTab, content: string): "applied" | "refused" {
  const hub = hubFor(tab.id);
  if (hub !== undefined) {
    const next = content.replace(/\r\n?/g, "\n");
    const changes = next !== hub.text();
    const result = hub.personWrite(next);
    if (result === "applied" && changes) {
      notePersonWrite(tab.tabLifetimeId);
      bumpLocalEdit(tab.tabLifetimeId);
    }
    return result;
  }
  if (content === tab.content) return "applied";
  noteLocalEdit(tab.id);
  setTabContent(tab, content);
  return "applied";
}

/// The person's choice of a whole text for the tab, kept over what it holds: a recovery copy's Restore. A hub takes it as one built update under its allocator (`personBuiltWrite`), which says only which whole lines differ and so never merges into a peer's edit of those lines unasked, with its line ends made "\n". "refused" means no number could be given now (numbering is held while the allocator's lock is pending or in doubt, or the last number has a run queued or no fresh allocator), or a view composes: nothing changed, and the caller tries again later. Any other tab takes it as `setTabContentByPerson` does.
export function keepTabText(tab: FileTab, text: string): "applied" | "refused" {
  const hub = hubFor(tab.id);
  if (hub === undefined) return setTabContentByPerson(tab, text);
  const next = text.replace(/\r\n?/g, "\n");
  const changes = next !== hub.text();
  const result = hub.personBuiltWrite(next);
  if (result === "applied" && changes) {
    notePersonWrite(tab.tabLifetimeId);
    bumpLocalEdit(tab.tabLifetimeId);
  }
  return result;
}

/// The person's strip of the tab's trailing whitespace (Remove trailing
/// whitespace). A tab a hub holds takes it as the person's change of exactly
/// the runs the strip deletes, built over the hub's text, so a live preedit
/// beside them stays: a whole-text write would be a diff the hub can refuse
/// whole while a view composes. "refused" means the strip would delete a
/// character of a live preedit, and nothing changed; a strip that deletes
/// nothing is "applied" and counts no edit. A legacy tab takes the stripped
/// text as the person's whole-text write.
export function stripTabTrailingWhitespace(tab: FileTab, byOp?: string): "applied" | "refused" {
  if (closeBarrierRefuses({ lifetimes: [tab.tabLifetimeId] }, byOp)) return "refused";
  const hub = hubFor(tab.id);
  if (hub !== undefined) {
    // An editor view can still hold input CodeMirror has not read (a commit waiting for its next frame). Read now, it is in T before the strip is built over T; read after, by a Save's own drain, its trailing whitespace would be flushed unstripped. A live preedit stays a preedit, which the strip may not delete.
    hub.drainInput();
    const change = trailingWhitespaceChange(hub.text());
    const result = hub.personChange(change);
    if (result === "applied" && !change.empty) {
      notePersonWrite(tab.tabLifetimeId);
      bumpLocalEdit(tab.tabLifetimeId);
    }
    return result;
  }
  return setTabContentByPerson(tab, stripTrailingWhitespaceText(tab.content));
}

// The hub registry writes a tab through these, and finds it by id first.
configureTabDocs({
  liveTab: (id) => liveFileTabById(id) ?? undefined,
  setContent: setTabContent,
  setCaret: setTabCaret,
});

/// The draft file a terminal's Rich Prompt composer edits, recorded when the
/// composer creates it.
export function setRichPromptDraftPath(tab: TerminalTab, path: string): void {
  tab.richPromptDraftPath = path;
}
/// Rich Prompt composer caret mirror. The bubble's editor pushes every
/// selection change here so the caret survives a bubble remount, a window
/// reload, and a cross-window restore (serialized as SerTab.rpc alongside
/// the draft path).
export function setRichPromptCaret(
  tab: TerminalTab,
  from: number,
  to: number,
): void {
  tab.richPromptCaret = { from, to };
}
/// Rich Prompt bubble height mirror, committed when a drag-resize ends.
export function setRichPromptHeight(tab: TerminalTab, height: number): void {
  tab.richPromptHeight = height;
}
export function setTabInspectorOpen(tab: FileTab | TerminalTab, open: boolean): void {
  tab.inspectorOpen = open;
}
export function setTabOutlineOpen(tab: FileTab, open: boolean): void {
  tab.outlineOpen = open;
}
/// The tab's own details and outline panel widths, set by a drag of the
/// panel's edge; without them the panels use the shared widths.
export function setTabInspectorWidth(tab: FileTab, width: number): void {
  tab.inspectorWidth = width;
}
export function setTabOutlineWidth(tab: FileTab, width: number): void {
  tab.outlineWidth = width;
}
function clampSlidePreviewIndex(index: number): number {
  if (!Number.isFinite(index)) return 0;
  return Math.max(0, Math.floor(index));
}
/// The tab's slide preview state, created on first use. The tab's own field is
/// returned rather than the assignment's value: an assignment evaluates to the
/// plain object assigned, not the reactive state the tab now holds. The tab sees
/// a write through the plain object only until that field has a signal, which a
/// read of the field or a write through the tab creates; after that, the write
/// misses it.
export function ensureTabSlidePreview(tab: FileTab): SlidePreviewTabState {
  if (!tab.slidePreview) tab.slidePreview = { open: false, index: 0, mode: "preview" };
  return tab.slidePreview;
}
export function setTabSlidePreviewOpen(tab: FileTab, open: boolean): void {
  ensureTabSlidePreview(tab).open = open;
}
export function setTabSlidePreviewIndex(tab: FileTab, index: number): void {
  ensureTabSlidePreview(tab).index = clampSlidePreviewIndex(index);
}
export function setTabSlidePreviewMode(
  tab: FileTab,
  mode: SlidePreviewMode,
): void {
  ensureTabSlidePreview(tab).mode = mode;
}
export function setTabStyleToolbarOpen(tab: FileTab, open: boolean): void {
  tab.styleToolbarOpen = open && tabHasStyleToolbar(tab);
}
export function setTabSyntaxHighlight(tab: FileTab, on: boolean): void {
  tab.syntaxHighlight = on;
}
export function setTabHighlightTrailingWhitespace(tab: FileTab, on: boolean): void {
  tab.highlightTrailingWhitespace = on;
}
export function setTabCodeBlocksCollapsed(tab: FileTab, collapsed: boolean): void {
  tab.codeBlocksCollapsed = collapsed;
}
/// The user's read-only toggle for the tab, the status bar's lamp.
export function setTabReadMode(tab: FileTab, on: boolean): void {
  tab.readMode = on;
}

/// Whether a tab represents an unsaved buffer.
export function isDirty(t: Tab): boolean {
  if (t.kind !== "file") return false;
  if (t.loading) return false;
  return holdsUnsavedText(t);
}

// ---- autosave + CAS conflict prompt -------------------------------------

// Debounce window for idle autosave. Picked short enough that data loss
// from a crash is small, long enough that bursty typing doesn't
// hammer the disk + watcher.
const AUTOSAVE_DEBOUNCE_MS = 800;
const autosaveTimers = new Map<string, ReturnType<typeof setTimeout>>();
/// The running save of each tab that has one, by the tab's lifetime, which
/// a later call for that life joins. A tab reopened under a closed tab's id
/// is another life: its save is its own, and never the closed life's, whose
/// write may still be out. Reactive, for `saveInFlightOrFailed`.
const savingTabs = new SvelteMap<string, Promise<SaveHold>>();
/// The tab as the running classic save's current pass found it when the pass began: its path, the renames it had followed (`renamesFollowed`), the load whose text it held (`tabInstalledLoads`) and the count of its buffer replacements (`tabBufferReplacements`). Each pass writes the tab as it then is, so a failure is that pass's, whatever a call that joined the save found; a person's Save and an autosave judge a failure by it (`saveTabByPerson`, `scheduleAutosave`). One object per running save, by the tab's lifetime, updated as each pass begins (`runSave`).
type ClassicSaveIssue = { path: string; renames: number; installed: number | undefined; replaced: number | undefined };
const classicSaveIssues = new Map<string, ClassicSaveIssue>();
const savingTabActivity = $state<Record<string, boolean>>({});
/// The lifetimes whose running save is with the tab's live session: the
/// session was asked and has not answered. Such a save writes through no
/// request of its own, and what it waits on is the session's to settle, so
/// a close reads the session for it and not the save (`writesOut`).
/// Reactive, for `saveInFlightOrFailed`.
const savesWithSession = new SvelteSet<string>();
/// How many classic writes are out for each path, whatever life sent them.
/// A tab reopened while the write of the life that closed is still out reads
/// it here: its own life has no save running. Reactive, for
/// `isClassicSaveRunning`.
const classicWritesOut = $state<Record<string, number>>({});
/// The lifetimes whose classic write has handed its request to fetch and not had its answer: a close's hold refuses only a request not sent yet (`closeRefusesSend`).
const classicRequestsSent = new Set<string>();

/// The tab the layout holds under `tabId`. Read untracked, so a caller's
/// effect follows the save state it reads and not the layout.
function openTabOf(tabId: string): FileTab | null {
  return untrack(() => liveFileTabById(tabId));
}

/// Reactive membership for session acquisition: a classic save of the tab's
/// life runs, or a classic write to the tab's path is out, also one a life
/// that closed sent before the tab opened again. A live session taken then
/// would meet that write as another writer's. The editor observes this only
/// while it has no session, so an attached save never releases one.
export function isClassicSaveRunning(tabId: string): boolean {
  const open = openTabOf(tabId);
  if (open === null) return false;
  return savingTabActivity[open.tabLifetimeId] === true || (classicWritesOut[open.path] ?? 0) > 0;
}

/// The saves of the life `lifetime` that are out and can still write the
/// tab's text by a request of their own, each as a promise that ends where
/// the save does and never rejects: its classic save once it is past its
/// live session's answer, queued passes included, and its Save as new draft.
/// A save still with its session is not one of them. Reactive.
function writesOut(lifetime: string): Promise<void>[] {
  const out: Promise<void>[] = [];
  const classic = savesWithSession.has(lifetime) ? undefined : savingTabs.get(lifetime);
  if (classic !== undefined) out.push(classic.then(() => {}, () => {}));
  const draft = newDraftSaves.get(lifetime);
  if (draft !== undefined) out.push(draft);
  const copy = replicaExports.get(lifetime);
  if (copy !== undefined) out.push(copy);
  return out;
}

/// Whether a save of the life `lifetime` that is out may still write the tab's text once the person says yes to its close: a copy or a Save as new draft that is out, or a classic save whose request went out. A classic save that has not sent its request sends none once the close's drain is over: the close's hold refuses it (`closeRefusesSend`), and a yes closes the tab.
export function saveMayComplete(lifetime: string): boolean {
  return classicRequestsSent.has(lifetime) || newDraftSaves.has(lifetime) || replicaExports.has(lifetime);
}

/// The end of the saves of `tabId` that are out now (`writesOut`), as a
/// promise that never rejects; null when none is. Read untracked.
export function runningClassicSave(tabId: string): Promise<void> | null {
  const lifetime = openTabOf(tabId)?.tabLifetimeId;
  const running = lifetime === undefined ? [] : untrack(() => writesOut(lifetime));
  return running.length === 0 ? null : Promise.all(running).then(() => {});
}
/// The lifetimes whose running save is followed by another pass.
const saveAgainAfterCurrent = new Set<string>();

/// The tab lifetimes whose classic writes a close holds, each with the ops
/// of the closes holding it: a close of tabs or panes holds its own tabs; a
/// close of the window, or one the host asks for, holds every open file tab.
/// From the close's drain until it ends, none of them takes an autosave, a
/// queued pass behind a running save or any other write of its text, so
/// nothing the person did not decide reaches the file while the close
/// decides; the one exception is a tab's close's own save attempt, which
/// names the op. A save already running is left to finish. Two closes can
/// hold one tab at once (a report the host may still freeze, and the close
/// that came after it), and each ends its own hold only. The sets are
/// replaced, never changed in place, so a reader sees each change.
const classicSuspensions = new SvelteMap<string, ReadonlySet<string>>();

// A live page close covers even tabs opened while it waits. Once the host
// has a report, only its named lifetimes wait for the host's decision.
interface ReportHold {
  lifetimes: ReadonlySet<string>;
  retire(): void;
}
const pageHolds = new SvelteMap<string, ReportHold | null>();

export function holdPageClassicWrites(opId: string, report: ReportHold | null = null): void {
  pageHolds.set(opId, report);
}

/// The closes whose drain is waiting now on the classic saves of their tabs that were already running when they took the writes (`drainWaitsOnSaves`).
const drainsWaitingOnSaves = new Set<string>();

/// Run `wait`, the drain of the close `opId` waiting on the classic saves of its tabs that were already running as it took their writes. Such a save was admitted before the close held its tab and is left to finish: its request still goes out once its base is hashed while the wait runs (`closeRefusesSend`). Past the wait, which ends where those saves did, at the drain's deadline or at its abort, the close's hold refuses that request as any other write, since a question, a consent or a report can follow.
export async function drainWaitsOnSaves(opId: string, wait: Promise<void>): Promise<void> {
  drainsWaitingOnSaves.add(opId);
  try {
    await wait;
  } finally {
    drainsWaitingOnSaves.delete(opId);
  }
}

/// A host dialog can end without notifying the page. The person's next
/// action retires its report synchronously, before the write is tried.
export function notePersonWrite(lifetime: string): void {
  for (const report of untrack(() => [...pageHolds.values()])) {
    if (report?.lifetimes.has(lifetime)) report.retire();
  }
}

/// Explicit recovery actions can end an idle report but must wait for an
/// active close to release the tab.
export function activeClassicWriteHold(lifetime: string): boolean {
  return classicSuspensions.has(lifetime) || [...pageHolds.values()].includes(null);
}

export function resetPageHoldsForTests(): void {
  pageHolds.clear();
}

/// Whether a close holds the classic writes of the tab of `tabLifetimeId`:
/// its autosave arms nothing and a due one writes nothing. Reactive, so an
/// effect that skips such a tab runs again once no close holds it.
///
/// The hold of a close named in `waived` does not count.
export function classicWriteSuspended(tabLifetimeId: string, byOp?: string, waived?: ReadonlySet<string>): boolean {
  const ops = classicSuspensions.get(tabLifetimeId);
  if (ops) for (const op of ops) if (op !== byOp && !waived?.has(op)) return true;
  for (const [op, report] of pageHolds) {
    if (op !== byOp && !waived?.has(op) && (report === null || report.lifetimes.has(tabLifetimeId))) return true;
  }
  return false;
}

/// Whether a write of `t` must wait for a close: one holds the tab's writes
/// and the write is not that close's own (`byOp`). While two closes hold a
/// tab, the own write of either waits for the other.
function writeHeldByClose(t: FileTab, byOp?: string): boolean {
  return untrack(() => classicWriteSuspended(t.tabLifetimeId, byOp));
}

/// Hold the classic writes of `lifetimes` for the close `opId`, beside any
/// other close already holding them.
export function holdClassicWrites(opId: string, lifetimes: readonly string[]): void {
  for (const lifetime of lifetimes) {
    const ops = untrack(() => classicSuspensions.get(lifetime));
    if (ops?.has(opId)) continue;
    classicSuspensions.set(lifetime, new Set([...(ops ?? []), opId]));
  }
}

/// End the hold of the close `opId`, and of no other close. A tab no close
/// holds any more that is still open and holds a change no session saves is
/// autosaved again as if just typed. A close of the page that departed never
/// ends its hold, so nothing is armed again on a page that is going.
export function releaseClassicWrites(opId: string): void {
  const released = new Set<string>();
  const page = untrack(() => pageHolds.get(opId));
  if (page !== undefined) pageHolds.delete(opId);
  for (const [lifetime, ops] of untrack(() => [...classicSuspensions])) {
    if (!ops.has(opId)) continue;
    const rest = new Set(ops);
    rest.delete(opId);
    if (rest.size > 0) {
      classicSuspensions.set(lifetime, rest);
      continue;
    }
    classicSuspensions.delete(lifetime);
    released.add(lifetime);
  }
  if (released.size === 0 && page === undefined) return;
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind !== "file") continue;
      if (page !== null && !page?.lifetimes.has(t.tabLifetimeId) && !released.has(t.tabLifetimeId)) continue;
      if (writeHeldByClose(t)) continue;
      if (classicAutosaveDue(t)) scheduleAutosave(node.id, t.id);
    }
  }
}
/// Tabs whose user chose Overwrite and whose choice has met no answer yet.
/// The click adopts the conflict's token while the tab keeps the text it
/// loaded before the conflict, so a write built under the mark goes over
/// bytes the tab did not load and names no hash of that text. The mark ends
/// where the token and the loaded text agree again or the user is asked
/// again: at an accepted write of the tab, at a conflict answered to a write
/// built under it, at a write a live session took and could not write to the
/// file (503 `write_unflushed`) whose text and version the tab names, at
/// any outcome of a write built under it that went out while a rename moved
/// the tab off its path, back to it included (taken, refused, failed or
/// unanswered), and at a load, where it starts and where it ends, so a click
/// made while the tab loads marks nothing past that load. Past its end the
/// next save names the tab's base, its hash included. A write that meets no
/// answer or fails where the tab still stands, and a save that builds no
/// write, leave it, or the next save would name the hash the user chose to
/// write over and be refused for a file nobody changed since the click. It
/// goes with the adopted token and so outlives a close: a reopened tab
/// replays that token. An answer to a write built under it ends it also
/// where the tab closed while the write was out, so a tab opened under the
/// id since takes no choice that was answered. Each click has its own
/// identity, even where the person chooses the same token again.
type OverwriteChoice = { lifetime: string };
const overwritePending = new Map<string, OverwriteChoice>();

/// Settle only the choice the write was built under. A newer choice owns
/// its own token and cannot take the older write's answer.
function answerOverwrite(choice: OverwriteChoice | undefined): boolean {
  if (!choice) return true;
  if (overwritePending.get(choice.lifetime) !== choice) return false;
  overwritePending.delete(choice.lifetime);
  return true;
}
/// Whether an answer names the file by a time the tab can name it by.
function namesFileTime(answer: { mtime?: number | null; mtime_ns?: string | null }): boolean {
  return answer.mtime_ns != null || answer.mtime != null;
}

/// The missing-file tab the next file opened into its pane replaces, and how
/// that re-open ends (see `beginMissingFileReopen`).
let pendingMissingFileReopen: { tabId: string; by: "pick" | "open"; consented: boolean } | null = null;

/// Conflict dialog state. Populated when a save is refused as the write
/// conflict (an external edit landed, or a live authority requires explicit
/// preconditions). Mounted by
/// ConflictModal.svelte; closed via reloadConflictedTab,
/// overwriteConflictedTab, or dismissConflict, and by an accepted write of
/// its tab.
export const conflictDialog = $state<{
  open: boolean;
  /// Tab the conflict is for. Null when the dialog is closed.
  tabId: string | null;
  /// Tab path for display in the dialog (the user shouldn't have to
  /// guess which tab triggered the prompt).
  path: string;
  /// Mtime currently on disk per the server's 409 body. Used as the
  /// next CAS token whether the user reloads (refetch with this
  /// token) or overwrites (write with this token; another conflict
  /// re-prompts if a third edit landed in the meantime).
  currentMtime: number | null;
  currentMtimeNs: string | null;
  currentAuthorityVersion: number | null;
  /// The id of the session object that refused the write, per the same
  /// body. Overwrite adopts it with the version: a write that kept the id
  /// of an object that is gone would be refused again whatever its number.
  currentAuthorityEpoch: string | null;
  diskConflicted: boolean;
  /// The disk's file time the disk conflict holds, as a read named it when
  /// the question was asked again; never a refusal's file time, which is
  /// the session's. Absent where none named it.
  diskMtimeNs?: string | null;
  /// That disk side's name, as the same read or refusal named it with its
  /// time. Absent where none named it.
  diskSide?: string;
}>({
  open: false,
  tabId: null,
  path: "",
  currentMtime: null,
  currentMtimeNs: null,
  currentAuthorityVersion: null,
  currentAuthorityEpoch: null,
  diskConflicted: false,
});

type ConflictEntry = Omit<typeof conflictDialog, "open">;

function showConflict(entry: ConflictEntry): void {
  Object.assign(conflictDialog, entry, { open: true });
}

export function dismissConflict(): void {
  conflictDialog.open = false;
  conflictDialog.tabId = null;
  conflictDialog.path = "";
  conflictDialog.currentMtime = null;
  conflictDialog.currentMtimeNs = null;
  conflictDialog.currentAuthorityVersion = null;
  conflictDialog.currentAuthorityEpoch = null;
  conflictDialog.diskConflicted = false;
  conflictDialog.diskMtimeNs = undefined;
  conflictDialog.diskSide = undefined;
}

function findFileTabById(tabId: string): { paneId: string; tab: FileTab } | null {
  for (const [paneId, node] of Object.entries(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (found?.tab.kind === "file") return { paneId, tab: found.tab };
  }
  return null;
}

/// Whether the close barrier refuses a change of the text of the file tab
/// `tabId` names (`closeBarrierRefuses`): a close that captured that text
/// keeps or discards it, so nothing replaces, writes or resolves it first.
function barrierRefusesTab(tabId: string | null, byOp?: string): boolean {
  const found = tabId === null ? null : findFileTabById(tabId);
  return closeBarrierRefuses({ lifetimes: found ? [found.tab.tabLifetimeId] : [] }, byOp);
}

/// What a change of the layout touches, for the close barrier: the panes it
/// changes and the lifetimes of the file tabs it closes or moves.
function paneTouch(paneIds: readonly string[], tabs: readonly (Tab | null)[]): { panes: readonly string[]; lifetimes: string[] } {
  return { panes: paneIds, lifetimes: tabs.flatMap((t) => (t?.kind === "file" ? [t.tabLifetimeId] : [])) };
}

/// The file tab `layout` holds for `tabId` right now, or null when no pane
/// holds it. Every path that moves a tab puts a NEW object there (see
/// `cloneTab`), so a reference captured once stops being the object the rest
/// of the app reads: a holder that outlives a move resolves through here on
/// each access instead of keeping the tab it was handed.
///
/// While Hybrid Nav is up the app renders the draft (`activeLayout`), whose
/// panes hold this same object for a file tab, and the commit keeps it. So
/// this is the tab the person sees in the mode and out of it, and the one
/// place its text and base are.
export function liveFileTabById(tabId: string): FileTab | null {
  return findFileTabById(tabId)?.tab ?? null;
}

/// Whether Hybrid Nav's draft holds file tab `tabId` after the layout let it
/// go. The draft is built of the layout's own file tabs and stages none, so
/// a file tab it holds and the layout does not is one the layout closed
/// during the mode. The window draws the draft, so an editor can still be
/// mounted on that tab, over text the person closed: nothing takes a live
/// session for it, so nothing dials for it or sends its text again.
///
/// Read outside the caller's tracking. A tab's host asks this from the effect
/// that takes and releases its session, and that effect must not re-run for
/// every tab when the mode begins or the layout changes.
export function draftHoldsClosedFileTab(tabId: string): boolean {
  return untrack(() => {
    const draft = paneMode.active ? paneMode.draft : null;
    if (!draft || liveFileTabById(tabId)) return false;
    return Object.values(draft.nodes).some((node) => node.kind === "leaf" && findTabInPane(node, tabId)?.tab.kind === "file");
  });
}

/// Whose text a disk conflict's resolution kept: the disk's (a reload) or
/// the server's own (an overwrite of the disk).
export type ResolutionTook = "disk" | "server";

/// The text a resolution's answer carries, with the version, the id of the
/// server object that counts it and the file's time that name it.
export type ResolvedText = {
  content: string;
  version: number | null;
  epoch: string | null;
  mtimeNs: string | null;
};

/// Adopt the answer of a disk conflict's resolution, which kept the text
/// `took` names, on the tab the layout holds now: a move during the resolve
/// replaced the object the caller resolved. The conflict ends here.
///
/// A tab a pump holds takes the answer through its pump (`tookResolution`): the pump attaches again and its engine takes what the server holds, so the answer's text is never written over the hub's, where it would go out as the tab's own edit and remove edits the server has not confirmed yet. A drawing's session takes an Overwrite's answer where a board holds its scene: the tab's scene, its version and its conflict with the disk are that session's word, and the answer replaces none of them.
///
/// Any other tab takes the answer's text, saved text and tokens here, and
/// its marks end with the buffer the answer replaces (create only too, where
/// the answer names the file's time), unless it holds text past its base,
/// other than the answer's, and the person kept the server's text: the tab
/// then keeps its text, the base it descends from and its marks, the status
/// line says its text was not written, and its next save meets the server,
/// settled now, as a write or a conflict. So does a drawing's tab wherever
/// its session does not take the answer: on a Reload, whose scene the board
/// is seeded from again, and on an Overwrite while no board has adopted the
/// session's scene or the session has stopped owning the saves.
function adoptConflictResolution(tab: FileTab, response: FileResponse, took: ResolutionTook): void {
  const live = liveFileTabById(tab.id) ?? tab;
  if (resolutionMetNoFile(response)) {
    // A pumped tab takes nothing of such an answer: only a read of the file that finds none says it is gone, and its pump asks for one where its next attach, at the end of the resolution's hold, is refused.
    if (!pumpedLoad(live)) keepTextOverGoneFile(live, took === "disk" ? "Reload" : "Overwrite");
    return;
  }
  live.diskConflicted = response.disk_conflicted ?? false;
  takeConflictDisk(live, response);
  live.fsWritable = response.writable;
  live.error = null;
  live.fileMissing = null;
  live.externalChange = false;
  const answer: ResolvedText = {
    content: response.content,
    version: response.authority_version ?? null,
    epoch: response.authority_epoch ?? null,
    mtimeNs: response.mtime_ns ?? null,
  };
  const sessionTook = docResolutionHooks.some((take) => take(live.id, answer, took));
  // The answer's text replaces the tab's buffer where the person took the
  // disk's text, and where a tab with no session holds nothing past its base.
  // A write sent over the buffer that goes is not this buffer's
  // (`holdsWhatWasSentOver`).
  const installs = took === "disk" || (!sessionTook && (live.content === live.saved || live.content === response.content));
  if (installs) tabBufferReplacements.set(live.id, (tabBufferReplacements.get(live.id) ?? 0) + 1);
  if (sessionTook) {
    // What a load found on disk stays a pumped tab's claim: its text is its server's, not the answer's.
    if (took === "disk" && !pumpedLoad(live)) live.openedEmpty = response.content === "";
  } else if (installs) {
    // A hub's text is written through the hub alone, and only a load installs into it: a tab that holds one keeps its text.
    if (!hubHoldsText(live)) live.content = response.content;
    live.saved = response.content;
    live.openedEmpty = response.content === "";
    live.savedMtime = response.mtime ?? null;
    live.savedMtimeNs = response.mtime_ns ?? null;
    live.authorityVersion = response.authority_version ?? null;
    live.authorityEpoch = response.authority_epoch ?? null;
    live.refusedUnwritten = false;
    live.unresolvedLivePush = false;
    // A Reload's answer replaces the buffer as a load's install does: the
    // live kinds end what they held for the buffer that went, a board stopped
    // for the tab's life included, which edits live again from here. Its
    // halted session goes, and the tab's host is told to take a session
    // again at once (`sessionRetakes`): unlike a load, which moves
    // `loading`, the answer moves nothing the host's eligibility reads.
    if (took === "disk") {
      const wasStopped = boardStopStands(live);
      noteBufferEnded(live.id);
      noteBufferReplaced(live);
      if (wasStopped) noteSessionRetake(live.id);
    }
    endUnsavedMark(live, "chosen");
    // An answer that names the file's time gives the tab a token. One that
    // names none (the file went) leaves create only standing.
    if (namesFileTime(response)) live.createOnly = false;
  } else {
    // The dialog closes and the tab still holds text the server lacks; the
    // status line says so.
    notify(`Overwrite wrote the server's text to ${live.path}. This tab's unsaved changes were not written; the tab keeps them.`);
  }
  mirrorToSiblings(live.path, response.content, live.id);
  for (const hook of docFallbackSavedHooks) hook(live.id);
}

/// Adopt a resolution that took the disk's content, the answer to a "reload". The live kinds are told before the answer is adopted: a pump attaches again and takes what the server holds, never the answer's text over its own, and a drawing's session ends what it held for the scene that went.
///
/// `over` is the tab's text when the Reload was asked for, and `editsAt` the
/// person's edits of it then (`editedSince`). The editor stays writable
/// while the request is out, and what the person entered since is not the
/// text the person chose to give up, so an answer that would replace it replaces
/// nothing: the tab keeps its text and its base, and the status line says
/// the reload was not applied. The server's document is the file's all the
/// same. A live session brings that to the editor as another writer's
/// change, under what was typed, and has said on its own socket what the
/// server holds since the answer was made, so nothing of the answer is
/// written over what the session mirrors, its word of the disk conflict
/// included. A tab with no session has only the answer: it takes the
/// conflict's end from it and is told by the changed-on-disk banner, and
/// its next save meets the file as a write or the conflict. A drawing's
/// session holds its tab's saves only through a connection outage, so
/// outside one the drawing's tab takes the conflict's end from the answer
/// too, as it must: a Reload that changes the scene reaches the session as
/// an update, which says nothing of the conflict.
///
/// With no edit of the person's since the choice, an answer older than another writer's change its session heard since (`heardPastAnswer`) leaves the tab on that writer's newer text or scene, never on the answer's: what the person gave up goes, and nothing is said. A drawing's session whose bound board shows its scene keeps the scene it heard (`keptPastReload`), and the tab takes only the conflict's end from the answer; a pumped tab, whose version fields are its load's and say nothing of what its pump heard since, is not asked this, and its pump attaches again and takes the newer text from the server, as a drawing's next board's bind brings its scene where no board was bound.
function adoptDiskResolution(tab: FileTab, response: FileResponse, over: string, editsAt: number): void {
  const asked = liveFileTabById(tab.id) ?? tab;
  if (!resolutionMetNoFile(response) && editedSince(asked, over, response, editsAt)) {
    if (!pumpedLoad(asked) && !docSavePausedQueries.some((q) => q(asked.id))) {
      asked.diskConflicted = response.disk_conflicted ?? false;
      if (response.content !== asked.saved) asked.externalChange = true;
    }
    notify(`Reload of ${asked.path} was not applied: the tab was edited while it read. The tab keeps its text.`);
    return;
  }
  if (!resolutionMetNoFile(response)) {
    if (response.authority_version == null) {
      // An answer that names the file's time and no session's version read a
      // file no session holds: the session let go of the file it resolved,
      // and another program put this one at the path since. The tab takes it
      // as a load takes a file. Its live session, a drawing's as a
      // document's, is released first, so nothing of that session judges the
      // text, and the `removed` frame the server sent on its socket before
      // this answer, which can arrive after it, reaches no session to mark
      // the tab missing; the install below takes the text and the file's
      // tokens. A drawing's appState claim was picked on the board the
      // answer replaces, so it ends before the release, which would hand it
      // on to the session the tab takes next. The tab's host takes that
      // session at once (`sessionRetakes`), as it does once a load ends.
      if (isExcalidraw(tab.path)) for (const hook of docTookDiskHooks) hook(tab.id);
      releaseDocSessionForTab(tab.id, true);
      noteSessionRetake(tab.id);
    } else if (!pumpedLoad(asked) && heardPastAnswer(asked, response) && keptPastReloadHooks.some((kept) => kept(asked.id))) {
      // The conflict's end is the answer's word, as a Reload that changes the
      // scene sends no snapshot. The tab took the Reload, if not the
      // answer's scene: the changed-on-disk banner ends, as at an adopted
      // answer, and a clean tab of the path in this window takes the scene
      // the tab ends on, as it takes an adopted answer's text.
      const kept = liveFileTabById(tab.id) ?? asked;
      kept.diskConflicted = response.disk_conflicted ?? false;
      takeConflictDisk(kept, response);
      kept.externalChange = false;
      mirrorToSiblings(kept.path, kept.content, kept.id);
      return;
    } else {
      for (const hook of docTookDiskHooks) hook(tab.id);
    }
  }
  adoptConflictResolution(tab, response, "disk");
}

/// Whether `t` names a version of the answer's server object past the one
/// the `answer` was made at: another writer's change after it, which the
/// tab's session heard before the answer reached the page.
function heardPastAnswer(t: FileTab, answer: FileResponse): boolean {
  const version = answer.authority_version ?? null;
  if (t.authorityVersion == null || version === null) return false;
  return (t.authorityEpoch ?? null) === (answer.authority_epoch ?? null) && t.authorityVersion > version;
}

/// The person's own edits of each tab, counted: a document editor's input
/// and a board's new strokes and picks, never a session's remote change, a
/// rebase over one, or a flush that brings either into the tab
/// (`noteLocalEdit`).
const localEdits = new Map<string, number>();

/// Count an edit the person made in `tabId`'s editor or board, here and in
/// the count of the tab's lifetime (`bumpLocalEdit`). The tab is looked up
/// untracked, so a caller inside an effect does not come to follow the
/// layout.
export function noteLocalEdit(tabId: string): void {
  localEdits.set(tabId, (localEdits.get(tabId) ?? 0) + 1);
  const tab = untrack(() => liveFileTabById(tabId));
  if (tab) bumpLocalEdit(tab.tabLifetimeId);
  if (tab) notePersonWrite(tab.tabLifetimeId);
}

function localEditsOf(tabId: string): number {
  return localEdits.get(tabId) ?? 0;
}

/// The count of the person's edits of `t` a resolution's answer is judged by (`editedSince`): a pumped tab's editor counts them for the tab's lifetime alone (`bumpLocalEdit`), so its count is that one; any other tab's is the tab's own (`noteLocalEdit`).
function personEditsOf(t: FileTab): number {
  return replicaReadingOf(t) === null ? localEditsOf(t.id) : localEditRevision(t.tabLifetimeId);
}

/// Test seam: the person's edits counted for `tabId`.
export function localEditsForTests(tabId: string): number {
  return localEditsOf(tabId);
}

/// Whether the person edited `t` since a request was made over `over`, when it had `editsAt` edits: text the `answer` must not replace. A tab a pump or a live session holds is judged by the person's edits alone (`personEditsOf`): that session brings the request's own change, as a Reload's update reaches the socket before its answer, and another writer's change after it, and lays what the person entered before choosing under or over them, and none of that is the person's edit since. Such a tab takes the answer with what the session held for the text given up going with it (`tookDisk`), and the snapshot the session then takes brings another writer's change after the answer, newer than it, to the tab; a drawing's session that heard such a change keeps its scene instead (`keptPastReload`). A tab no session holds changes only by the person's hand, so its text decides: changed from `over` to other text than the answer's.
function editedSince(t: FileTab, over: string, answer: FileResponse, editsAt: number): boolean {
  flushTabEdits([t]);
  if (pumpedLoad(t) || isDocAttached(t) || docSavePausedQueries.some((q) => q(t.id))) return personEditsOf(t) !== editsAt;
  return t.content !== over && t.content !== answer.content;
}

/// Whether a resolution's answer met no file: it says the file is gone, or
/// names no file time. A session whose reload found its file gone lets go
/// of the file and of its text, and answers with that text, which no file
/// and no record holds; an answer that names no file time names nothing the
/// tab could take as its file.
function resolutionMetNoFile(response: FileResponse): boolean {
  return response.removed === true || !namesFileTime(response);
}

/// What the save line says of a tab whose text a resolution found no file
/// for.
const FILE_GONE_REASON = "the file was deleted before its text was written";

/// A resolution met no file: the session that held the conflict let go of
/// the file and of the text it held, so the tab holds the only copy of its
/// text. It keeps that text and its base, its missing state, which nothing
/// that names no file time ends, and is marked unsaved, so a close asks
/// or saves and Save here writes the text again. The conflict is over.
function keepTextOverGoneFile(live: FileTab, verb: string): void {
  live.diskConflicted = false;
  if (!live.fileMissing) markTabFileMissing(live.id);
  withholdLiveSave(live, FILE_GONE_REASON);
  notify(`${verb} found ${live.path} gone. The tab keeps its text.`);
}

/// Discard the in-memory buffer for the conflicted tab and re-fetch
/// from disk. The user picked Reload: their unsaved edits go away,
/// the disk version takes over.
export async function reloadConflictedTab(byOp?: string): Promise<void> {
  if (barrierRefusesTab(conflictDialog.tabId, byOp)) return;
  const asked: ConflictEntry = { ...conflictDialog };
  const tabId = conflictDialog.tabId;
  const diskConflicted = conflictDialog.diskConflicted;
  dismissConflict();
  if (!tabId) return;
  const found = findFileTabById(tabId);
  if (!found) return;
  if (diskConflicted) {
    const choice = beginDiskChoice(found.tab, byOp);
    let over = found.tab.content;
    let editsAt = personEditsOf(found.tab);
    try {
      await sendResolution(choice, "reload", chosenInDialog(asked), (live, response) => {
        adoptDiskResolution(live, response, over, editsAt);
      }, () => {
        flushTabEdits([found.tab]);
        over = (tabOfLife(found.tab) ?? found.tab).content;
        editsAt = personEditsOf(found.tab);
      });
    } catch (e) {
      const live = choice.current();
      if (!live) return;
      // No session holds the path (404): the file decides, as for a tab
      // with no session. Any other refusal resolved nothing, and the
      // question is asked again.
      if (e instanceof ApiError && e.status === 404) {
        await loadWhereNoSessionResolved(live, over, byOp);
        return;
      }
      notify(`Reload failed: ${(e as Error).message}`);
      await askConflictAgain(asked, choice);
    }
    return;
  }
  await loadTabContent(found.tab.id, found.tab.path, undefined, undefined, false, byOp, false, true);
}

/// Open again a conflict's question whose resolution the server refused: the
/// dialog closed at the click, and nothing was resolved. The question named
/// what the refusal that opened it found, and the server's refusal says that
/// may not be what holds the path now: a session that holds no file time
/// refuses a write that names only its version over a file another program
/// put at the path as the disk's conflict, and refuses to resolve one until
/// the watcher has told it of that file. Asked again as it was, the question
/// would send the same request over the same state. The page reads the path
/// once and asks with what that read names (the file's time, the session's
/// version and object, whether a session holds a disk conflict), so each
/// answer is to the state the server reports. A read that fails asks
/// nothing, and the status line says so; the tab keeps its text either way.
/// Only while the tab is at the path the question was for and no other
/// question opened meanwhile.
///
/// An Overwrite refused as stale is asked again so too, a drawing's as a
/// document's, even where the read names the very state it was refused over:
/// that read is a word the server has not caught up with (the file is not
/// that side yet, and the conflict takes it in), and an Overwrite asked
/// again over the side the conflict holds lands.
async function askConflictAgain(asked: ConflictEntry, choice: DiskChoice): Promise<void> {
  if (conflictDialog.open || asked.tabId === null) return;
  const read = await readToAskAgain(choice.path);
  if (read === null || conflictDialog.open || !takeConflictRead(choice, read)) return;
  showConflict({
    ...asked,
    currentMtime: read.mtime ?? null,
    currentMtimeNs: read.mtime_ns ?? null,
    currentAuthorityVersion: read.authority_version ?? null,
    currentAuthorityEpoch: read.authority_epoch ?? null,
    diskConflicted: read.disk_conflicted ?? false,
    diskMtimeNs: read.disk_conflicted ? read.conflict_disk_mtime_ns : undefined,
    diskSide: read.disk_conflicted ? read.conflict_disk_side : undefined,
  });
}

/// The disk side `t`'s disk conflict holds, its file time and its name: as
/// its live session's freshest word named it, or else as the last read or
/// answer that said the tab is in conflict named it; undefined where none
/// named it. Its time is null where the conflict is over a file that is gone.
function conflictDiskOf(t: FileTab): ConflictDisk | undefined {
  for (const query of diskConflictQueries) {
    const at = query(t.id);
    if (at !== undefined) return at;
  }
  return t.diskConflicted && t.diskConflictMtimeNs !== undefined
    ? { mtimeNs: t.diskConflictMtimeNs, side: t.diskConflictSide }
    : undefined;
}

/// The disk side a read or an answer names the conflict at its path holds:
/// undefined where it says no conflict or names no side's time.
function conflictDiskNamed(r: FileResponse): ConflictDisk | undefined {
  return r.disk_conflicted === true && r.conflict_disk_mtime_ns !== undefined
    ? { mtimeNs: r.conflict_disk_mtime_ns, side: r.conflict_disk_side }
    : undefined;
}

/// Record on `t` the disk side its conflict holds as the read or answer `r`
/// names it, its time and its name together, or none where `r` says no
/// conflict.
function takeConflictDisk(t: FileTab, r: FileResponse): void {
  t.diskConflictMtimeNs = r.disk_conflicted ? r.conflict_disk_mtime_ns : undefined;
  t.diskConflictSide = r.disk_conflicted ? r.conflict_disk_side : undefined;
}

/// What a resolution names, with the disk side an Overwrite decides over
/// where one is known: its time, and its name where the page was told one.
function overDisk(chosen: ChosenOver, disk: ConflictDisk | undefined): ChosenOver {
  if (disk === undefined) return chosen;
  return { ...chosen, diskMtimeNs: disk.mtimeNs, ...(disk.side !== undefined ? { diskSide: disk.side } : {}) };
}

/// Read `path` once to ask a resolution's question again, after the server
/// refused the answer to it, or to learn the disk side its conflict holds;
/// null where the read fails, which the status line says, and nothing is
/// asked. The sessions take the read only while the choice stands.
async function readToAskAgain(path: string): Promise<FileResponse | null> {
  try {
    return await api.read(path);
  } catch (e) {
    notify(`${path} could not be read to ask again: ${(e as Error).message}. The tab keeps its text.`);
    return null;
  }
}

/// A read's disk side updates the sessions on this path before the choice
/// is asked again or sent. A stale read must reach neither.
function takeConflictRead(choice: DiskChoice, read: FileResponse): FileTab | null {
  const live = choice.current();
  if (!live) return null;
  const disk = conflictDiskNamed(read);
  if (disk !== undefined) for (const hook of readConflictDiskHooks) hook(choice.path, disk);
  return live;
}

/// What the conflict dialog showed of the session when the person answered:
/// the version and object the refusal or the read that opened it named. A tab
/// the dialog asks about takes no frame of the session, so that is all the
/// person was shown of it.
function chosenInDialog(asked: ConflictEntry): ChosenOver {
  return { version: asked.currentAuthorityVersion, epoch: asked.currentAuthorityEpoch };
}

/// What a tab showed of the server's document when the person chose: the version and object of the base it names. A pumped tab names the server text its replica last took; any other names the version its load or its drawing's session left on it, which the server's session may have passed, and the server then refuses the choice and the page asks again.
///
/// A tab that names no version has shown none of a session's text: its text was read over the files route. Where a live session of the page holds such a tab, the server's session can hold text the person never saw (another writer's, or this page's sent after a request it gave up on), and a resolution that names nothing would be judged with no guard and decide over all of it: null, and nothing is sent (`notShownSentence`). With no such session the tab names nothing, and its resolution is judged as one from the previous release is.
function chosenOnTab(t: FileTab): ChosenOver | null {
  // A pumped tab shows the server text its replica last took, whatever its load's fields still say.
  const base = replicaReadingOf(t) === null ? undefined : replicaBase(t.id);
  if (base !== undefined) return base === null ? null : { version: base.version, epoch: base.epoch };
  if (t.authorityVersion != null) return { version: t.authorityVersion, epoch: t.authorityEpoch ?? null };
  if (isDocAttached(t) || docSavePausedQueries.some((q) => q(t.id))) return null;
  return { version: null, epoch: null };
}

/// The server text a pumped tab shows (`replicaBase`), null where it has taken none, or undefined for a tab no pump holds.
function pumpedPosition(t: FileTab): { epoch: string; version: number } | null | undefined {
  return replicaReadingOf(t) === null ? undefined : replicaBase(t.id);
}

function samePosition(a: { epoch: string; version: number } | null | undefined, b: { epoch: string; version: number } | null | undefined): boolean {
  return a === b || (a != null && b != null && a.epoch === b.epoch && a.version === b.version);
}

/// What the status line says where a resolution from a tab is not sent: the
/// tab has shown none of the text its live session holds (`chosenOnTab`).
function notShownSentence(verb: string, path: string): string {
  return `${verb} was not sent: this tab has not shown the live text of ${path}, which it would decide over. Choose it again once the tab shows that text (live editing connected).`;
}

/// Whether the resolve route refused a resolution as chosen over a version, or
/// an object, the session no longer holds: it took nothing.
function isStaleResolution(e: unknown): boolean {
  return e instanceof ApiError && e.status === 409 && apiErrorCode(e) === "stale_resolution";
}

/// Whether a choice the person made for the tab `chosen` at `path` still
/// stands once a question or a read took a turn or more: the tab of that
/// life is open at that path, and no close that froze it since refuses a
/// change of its text (`byOp` is the caller's own close). A tab opened under
/// the id meanwhile was never chosen for, and a close that captured the
/// tab's text keeps or discards it as captured, so nothing is sent for
/// either.
function stillChosenFor(chosen: FileTab, path: string, byOp?: string, firstLoad = false): FileTab | null {
  const now = tabOfLife(chosen);
  if (!now || now.path !== path) return null;
  // A first read can finish while frozen only if there is still no buffer
  // to replace. Even an empty file holds a buffer once it has been read.
  if (firstLoad && !holdsBuffer(now)) return now;
  return closeBarrierRefuses({ lifetimes: [now.tabLifetimeId] }, byOp) ? null : now;
}

/// A later Reload or Overwrite can decide over the very same path, text
/// and file time. Only the latest choice may install or ask again.
const diskChoices = new Map<string, symbol>();
type DiskChoice = { path: string; byOp?: string; current(): FileTab | null };

/// A question leaves the previous choice current. Until the person
/// confirms, a reply to that choice still belongs to the tab.
function diskQuestion(tab: FileTab, byOp?: string): DiskChoice {
  return trackDiskChoice(tab, diskChoices.get(tab.id) ?? Symbol(), byOp);
}

function beginDiskChoice(tab: FileTab, byOp?: string, firstLoad = false): DiskChoice {
  return trackDiskChoice(tab, Symbol(), byOp, firstLoad);
}

function trackDiskChoice(tab: FileTab, token: symbol, byOp?: string, firstLoad = false): DiskChoice {
  const path = tab.path;
  diskChoices.set(tab.id, token);
  return {
    path, byOp,
    current: () => diskChoices.get(tab.id) === token ? stillChosenFor(tab, path, byOp, firstLoad) : null,
  };
}

/// Resolve a live-session conflict explicitly, or adopt the
/// server-reported on-disk mtime as the classic path's next CAS
/// token. Another external edit still re-prompts.
export async function overwriteConflictedTab(byOp?: string): Promise<void> {
  if (barrierRefusesTab(conflictDialog.tabId, byOp)) return;
  const asked: ConflictEntry = { ...conflictDialog };
  const tabId = conflictDialog.tabId;
  const currentMtime = conflictDialog.currentMtime;
  const currentMtimeNs = conflictDialog.currentMtimeNs;
  const currentAuthorityVersion = conflictDialog.currentAuthorityVersion;
  const currentAuthorityEpoch = conflictDialog.currentAuthorityEpoch;
  const diskConflicted = conflictDialog.diskConflicted;
  if (tabId && !diskConflicted) {
    const tab = liveFileTabById(tabId);
    if (tab) {
      notePersonWrite(tab.tabLifetimeId);
      if (closeRefusesWrite(tab, byOp)) return;
    }
  }
  dismissConflict();
  if (!tabId) return;
  const found = findFileTabById(tabId);
  if (!found) return;
  if (diskConflicted) {
    const choice = beginDiskChoice(found.tab, byOp);
    try {
      // The Overwrite decides over the disk side its conflict holds, as a
      // read or the session's refusal named it when the question was asked,
      // or as the tab's session or last read named it; never the refusal's
      // file time, which is the session's.
      let disk = asked.diskMtimeNs !== undefined ? { mtimeNs: asked.diskMtimeNs, side: asked.diskSide } : conflictDiskOf(found.tab);
      if (disk?.side === undefined) {
        const read = await readToAskAgain(choice.path);
        if (!read || !takeConflictRead(choice, read)) return;
        disk = conflictDiskNamed(read) ?? disk;
      }
      const over = overDisk(chosenInDialog(asked), disk);
      await sendResolution(choice, "overwrite", over, (live, response) => {
        adoptConflictResolution(live, response, "server");
      });
    } catch (e) {
      if (!choice.current()) return;
      const uncertain = reportUncertainOutcome("Overwrite", e, null);
      notify(uncertain ?? `Overwrite failed: ${(e as Error).message}`);
      // A refusal resolved nothing, and the server still holds the conflict:
      // the question is asked again. Not where the overwrite may have been
      // made (no answer in time), nor where no session holds the path
      // (404): there is no server text to overwrite with, and the tab's next
      // save meets the file.
      if (uncertain === null && !(e instanceof ApiError && e.status === 404)) {
        await askConflictAgain(asked, choice);
      }
    }
    return;
  }
  // Overwrite is a classic write of the tab's text and passes the gate every one passes. A text tab whose classic save is held adopts nothing of the refusal, and no write is sent. The save is still asked for, so the hold says why on the save line. A drawing keeps the adoption it had.
  if (isExcalidraw(found.tab.path) || !isDocSavePaused(found.tab)) {
    // A click during a load builds no write and ends with that load.
    if (!found.tab.loading) diskChoices.delete(tabId);
    found.tab.savedMtime = currentMtime;
    found.tab.savedMtimeNs = currentMtimeNs;
    found.tab.authorityVersion = currentAuthorityVersion;
    found.tab.authorityEpoch = currentAuthorityEpoch;
    found.tab.diskConflicted = diskConflicted;
    const lifetime = found.tab.tabLifetimeId;
    overwritePending.set(lifetime, { lifetime });
    // The person chose to write over the file, by the refusal's token. A
    // refusal that names no file time met no file, and gives the tab no
    // token: this write creates only too, so a file another program put at
    // the path since is met as a new conflict, never replaced, and the tab's
    // writes after it create only until an answer names a time.
    if (namesFileTime({ mtime: currentMtime, mtime_ns: currentMtimeNs })) found.tab.createOnly = false;
  }
  // The pass the click's save runs or joins, read in the turn it starts, as a person's Save reads it (`saveTabByPerson`).
  const own = classicSaveIssue(found.tab);
  const saving = performSave(found.tab, byOp);
  const issue = classicSaveIssues.get(found.tab.tabLifetimeId) ?? own;
  try {
    await saving;
  } catch (e) {
    // The modal awaits nothing of the click, so a failed write is said on
    // the tab's save line, as a failed autosave is. The write took a turn
    // or more, and its failure is said only to the tab whose text it
    // carried (`tabOfFailedIssue`): a tab moved meanwhile, back to the same
    // path included, reloaded or closed is told nothing of it.
    const live = tabOfFailedIssue(found.tab, issue);
    if (live !== null) sayClassicSaveFailure(live, e);
  }
}

// ---- live session integration (docSyncReplica / sceneSync .svelte.ts) -----
// Each sync module registers these hooks at ITS module load; tabs never
// imports either (the import edge points sync module -> tabs), so the
// classic save path below runs unchanged when no module is present (unit
// tests that never import one, minimal bundles). The slots are arrays: a
// tab holds at most one live session KIND, so consumers iterate in
// registration order and the first non-classic answer wins.

/// Save-funnel delegate: "saved" consumed the save (every local edit is confirmed and the authority flushed to disk); "degraded" and "classic" fall through to the PUT path below. "unresolved" keeps the buffer without starting a competing PUT. "refused" writes nothing either: the buffer is not the tab's to write, in any state of its session, and a session that is still the tab's has written on the save line why the file was not saved. "held" is a pump's answer for a Save it did not complete: nothing is written another way, and its reason is on the tab's save line. "unproved" consumed the save as "saved" does, except that newer edits reached the authority before its flush answered, so the file is not proved to hold the tab's text.
///
/// A pump answers "saved", "unproved" or "held" for the tab it holds, and "classic" for any other; it never hands a save to the PUT path. A drawing's session answers "degraded" and "unresolved" for a save its flush could not complete.
///
/// `beforeSave` is the caller's step for the turn a pump takes the Save: a pump's delegate runs it just before it hands the Save to its pump, so an edit it makes goes out in that Save's own exchange and not by a push ahead of it. Every other delegate ignores it.
///
/// `saveHere` says the save is the person's Save here of the tab (`savesHere`), which a hold on the tab's automatic writes may let through (`LiveSessionKind.holdsClassicWrite`).
export type DocSaveDelegate = (
  t: FileTab,
  beforeSave?: () => void,
  saveHere?: boolean,
) => Promise<"saved" | "unproved" | "degraded" | "classic" | "unresolved" | "refused" | "held">;

export type PushSettlement = "settled" | "unresolved";

export const UNRESOLVED_LIVE_PUSH_REASON = "the previous live push has not been confirmed";

/// The save line of a board stopped for its tab's life (`boardStopStands`).
/// It names a reopen as the way back to editing live, and a reopened tab is
/// a new life no stop holds, so the reopen takes it off (`tabForReopen`).
export const BOARD_STOPPED_REASON =
  "the server could not confirm this drawing's live session, so its edits stay in this tab; close and reopen it to edit it live again";

/// The save line of a write a board's follow of a move holds
/// (`boardRefusesClassicWrite`), until the follow proves where the file is.
/// A reopened tab is a new life no follow carries on into, so the reopen
/// takes it off (`tabForReopen`).
export const BOARD_FOLLOW_REASON = "this drawing's file is moving, so its edits stay in this tab until the server says where it is";

/// The object the layout holds now for `t`'s tab, which a move may have
/// put in the place of `t`, or `t` itself once the layout holds no tab of
/// its life. A tab reopened under the same id is another life, and what a
/// session of the closed life marks as it ends (a push in doubt, an unsaved
/// mark, the line saying why) is not of that tab.
function layoutTabOfLife(t: FileTab): FileTab {
  const live = liveFileTabById(t.id);
  return live !== null && live.tabLifetimeId === t.tabLifetimeId ? live : t;
}

/// Preserve a save refusal on the tab object the layout holds now for the
/// tab's life (`layoutTabOfLife`). A move can replace it while the flush
/// and settle bounds are running. With no session mirrored on the tab, a
/// line its session's end settled about the push stays: it says more than
/// the bare fallback. So does the line of a board stopped for the tab's
/// life (`boardStopStands`): it says why nothing of the board is written,
/// and holds until the person's Reload or a reopen, while a push in doubt
/// is only part of what it keeps.
export function withholdUnresolvedLiveSave(t: FileTab): void {
  const live = layoutTabOfLife(t);
  live.unresolvedLivePush = true;
  live.unresolvedLiveSave = true;
  const keeps = live.saveError?.startsWith("Save unconfirmed:") || (live.saveError != null && boardStopStands(live));
  live.saveError = keeps ? live.saveError : UNRESOLVED_LIVE_PUSH_REASON;
}

/// Mark a tab whose text the live session cannot say is written (a save it keeps and could not complete, a write error the server reported): the tab reads unsaved and its save line says why, until `endUnsavedMark`. No push is marked unanswered: that mark holds the classic save past the session's end, and a held save alone says nothing of any push.
export function withholdLiveSave(t: FileTab, reason: string): void {
  const live = layoutTabOfLife(t);
  live.unresolvedLiveSave = true;
  live.saveError = reason;
}

/// What may end a tab's unsaved mark (`unresolvedLiveSave`). The mark says
/// the tab's text is not known to be in the file, and it ends only where
/// that stops being so:
/// - "written": the text is known written, by a flush the live session
///   confirms or a snapshot that says the server's text is written, with
///   nothing typed since unconfirmed;
/// - "chosen": the person chose a text through its own path (a reload, the disk's text or Overwrite through the resolve route);
/// - "classic-save": a save over the files route that was accepted, which
///   only a tab whose session has ended sends.
/// Nothing else ends it: not a closed frame, an error frame, a stop for
/// good, a release, the snapshot bound, a refused push or a choice left
/// open.
export type UnsavedMarkEnd = "written" | "chosen" | "classic-save";

/// The one place the unsaved mark ends, for one of the causes above. A
/// write the live session confirmed ends what the save line said of the
/// channel, and on a document tab a failure of an earlier classic save too:
/// the text that save did not write is written now. A line about a state
/// that still holds stays, and a drawing keeps its line as it is, but for
/// the failure of a write its session took unflushed, still on the line as
/// that write's own (`unflushedWriteLines`): the flush wrote that text. A
/// chosen text or an accepted save leaves nothing to say. That write's
/// entry goes only with the mark of its own life: a closed life's session
/// ends the mark on its closed copy of the tab (`layoutTabOfLife`), and a
/// tab reopened under the id keeps its write's entry for its own flush.
function endUnsavedMark(t: FileTab, cause: UnsavedMarkEnd): void {
  t.unresolvedLiveSave = false;
  const unflushed = unflushedWriteLines.get(t.id);
  if (unflushed?.lifetime === t.tabLifetimeId) unflushedWriteLines.delete(t.id);
  if (cause !== "written") {
    t.saveError = null;
    return;
  }
  if (t.saveError === UNRESOLVED_LIVE_PUSH_REASON || t.saveError === DOC_SAVE_SENTENCES.diskConflict ||
      t.saveError?.startsWith("Save unconfirmed:") ||
      (!isExcalidraw(t.path) && t.saveError?.startsWith(CLASSIC_SAVE_FAILURE_PREFIX))) t.saveError = null;
  else if (unflushed?.lifetime === t.tabLifetimeId && unflushed.line !== null && t.saveError === unflushed.line) t.saveError = null;
}

/// A live flush or clean fresh-snapshot reconciliation confirms the uncertain push and saved buffer of the tab of `t`'s life (`layoutTabOfLife`). A session of a closed life confirms nothing of a tab reopened under its id: that tab's own write is confirmed by its own session or its own save.
export function clearUnresolvedLiveSave(t: FileTab): void {
  const live = layoutTabOfLife(t);
  live.unresolvedLivePush = false;
  endUnsavedMark(live, "written");
}

/// One live-session kind's whole integration with the classic save path.
///
/// Every member is required. A kind that fills only some of them is
/// indistinguishable at runtime from one whose sessions all answer no, so
/// the gap surfaces as a prompt that does not warn or a session that never
/// takes ownership back, with nothing to read. A member a kind has nothing
/// to do for is written here as a no-op, where the decision is visible.
export type LiveSessionKind = {
  save: DocSaveDelegate;
  /// Release `tabId`'s session, if this kind holds it. `immediate` skips
  /// the remount linger: tab close, rename rekey and file discard detach
  /// now, which also asks the server for a prompt flush.
  /// `leavingPath` says a rename is taking the tab from the path the
  /// session holds.
  release: (tabId: string, immediate: boolean, leavingPath?: boolean) => void;
  /// A resolution's request to the resolve route for `path` is out (`out`),
  /// a Reload's or an Overwrite's, or its answer has been dealt with. A kind
  /// that sends edits holds those of every session it has at that path
  /// meanwhile.
  resolving?: (path: string, out: boolean) => void;
  /// A move this page asked for, which was taking `source` (a file, or a
  /// folder with what is under it) away, has ended: followed, refused or
  /// failed (`endOwnMove`). A kind whose session held the server's word
  /// that its file went while that move was on its way asks the server again
  /// where the session is still at a path under `source`.
  ownMoveEnded?: (source: string) => void;
  /// The disk side `tabId`'s session's conflict named, its file time and its
  /// name, while it holds one: its time null over a file that is gone;
  /// undefined with no conflict or none named. What Overwrite disk decides
  /// over (`conflictDiskOf`).
  diskConflictAt?: (tabId: string) => ConflictDisk | undefined;
  /// A read of `path` named the disk side the server's conflict holds now:
  /// the sessions at the path take it as their freshest word of it.
  readConflictDisk?: (path: string, disk: ConflictDisk) => void;
  /// Does `tabId`'s session hold the tab's classic save? A document
  /// session answers true in every state until it has stopped for good,
  /// whatever its socket's state: it is the tab's one writer, and a write
  /// of the whole text beside it can double an edit. A drawing's session
  /// answers true while it is degraded by a CONNECTION outage that is
  /// still being retried (dead server), where the classic PUT is doomed
  /// and the buffer is left for the reattach diff-push.
  savePaused: (tabId: string) => boolean;
  /// Does `tabId`'s session hold state the DISK does not (unconfirmed
  /// edits, an in-flight push, or a confirmed-but-unflushed authority)?
  /// The force-reload prompt keys on this; for an attached tab
  /// `content === saved` only means "confirmed", not "on disk".
  unflushed: (tabId: string) => boolean;
  /// Does `tabId`'s session hold a change of this window's that no file is
  /// known to hold: a local edit it has not confirmed, a push in flight or
  /// in doubt, a change not yet offered, or a push of its own that changed
  /// the document and has not been flushed? Such a push of a session that
  /// has ended answers true too, until a flush or snapshot says it is
  /// written, a classic save lands (`fallbackSaved`), or the tab's buffer
  /// ends (`bufferEnded`). Another writer's unflushed change alone answers
  /// false. The answer is reactive: an effect or a derived that reads it
  /// runs again when it changes.
  localUnflushed?: (tabId: string) => boolean;
  /// A classic PUT for `tabId` just landed on disk. A drawing's session
  /// degraded with its channel still up uses this to resync and take
  /// ownership of saves back, so there is one writer again instead of a
  /// session that stays degraded-classic for the rest of its life. No
  /// classic write of a document's text lands while its session lives. Of
  /// either kind, what a released session of the tab kept for a push of its
  /// own that the server had not written ends: the file holds the tab's text.
  fallbackSaved: (tabId: string) => void;
  /// `tabId` took the disk's content through a conflict's resolution, which runs no load: its buffer is the answer's, and the user discarded with it whatever of this window's the session still held for the buffer that went. A pump attaches again for the server's text. A drawing's session ends its appState claim and drops the push it had queued and the elements and files it holds for no board; with no session, the record of the tab's life retires the claims it holds. A load tells a kind the same at its install, and so does this answer as it installs (`bufferReplaced`).
  tookDisk: (tabId: string) => void;
  /// A Reload `tabId` asked for was answered with a version older than a
  /// later writer's change its session heard, and the person made no edit
  /// since the choice. A session that can keep the scene it heard, under a
  /// bound board that shows it, drops what of this window's it held for the
  /// scene the person gave up, as at `tookDisk`, puts the scene it heard on
  /// the tab, and answers true; the tab then takes nothing of the answer but
  /// its conflict's end. An answer of false, as with no board bound, leaves
  /// the tab to take the answer as at any Reload, its version included.
  keptPastReload?: (tabId: string) => boolean;
  /// `tabId` takes the answer of a disk conflict's resolution, which kept the
  /// text `took` names. A session that holds the tab's saves takes what the
  /// tab takes of it, its text and the base it names, through its own gate,
  /// settles the unsaved mark and a push in doubt by what it knows, and
  /// answers true; the classic adoption then does none of it. A drawing's
  /// session answers true for an Overwrite's answer where a board holds its
  /// scene, and keeps the scene and the conflict with the disk as its frames
  /// said them. An answer of false leaves the classic adoption standing.
  tookResolution: (tabId: string, answer: ResolvedText, took: ResolutionTook) => boolean;
  /// `tabId`'s buffer ended: a load or a Reload's answer from the resolve
  /// route put the file's text in it, or the tab closed. What a released
  /// session of the tab kept for a push of its own that the server had not
  /// written protects that buffer, and ends with it (`localUnflushed`).
  bufferEnded?: (tabId: string) => void;
  /// A load's accepted install, or a Reload's answer the resolve route
  /// installed, put the file's text in tab `tabId`'s buffer, of life
  /// `lifetime`, in place of the one it held: the person's choice of the
  /// file's text. Only there: a load that installs nothing, a close, an
  /// Overwrite's answer and an answer that installs nothing call nothing. A
  /// drawing's record of that life, and of no other life under the tab's id,
  /// retires the claims picked on the buffer that went.
  bufferReplaced?: (tabId: string, lifetime: string) => void;
  /// Does the kind hold the classic write of tab `tabId`'s life `lifetime`
  /// asked for now, whether or not a session of it lives? `saveHere` says the
  /// write is the person's Save here of the tab (`saveMissingTabHere`). A
  /// drawing's answers true while its board follows a move of its file, whose
  /// destination nothing has proved yet, and once the server could not bind
  /// the board for the life: a write of the tab's text would go to a path the
  /// file may have left. Where the board's follow found the file gone from
  /// the tab's path, it answers true for every write but the person's Save
  /// here, which writes the file again, while the tab stays missing it there
  /// in the spell that finding marked (`missingSpellOf`). A kind that holds a
  /// write says why on the tab's save line. A life the kind keeps nothing for
  /// answers false.
  holdsClassicWrite?: (tabId: string, lifetime: string, saveHere: boolean) => boolean;
  /// A classic write takes tab `tabId`'s text, of life `lifetime`, now.
  /// The kind answers a token of its own, opaque here,
  /// that the write's answer hands back to it alone (`sourceWriteTaken`), or
  /// null for a life it keeps nothing for. A drawing's fences the write with
  /// the claim revision of the life's board.
  sourceWriteCaptured?: (tabId: string, lifetime: string) => unknown;
  /// The write `token` fenced reached the tab of its life at the address and
  /// renames it was sent over, holding the text of the load it held then: it
  /// landed (`written`), or a live session took it and could not write the
  /// file, naming the version it holds the text at (`unflushed`). Any other
  /// answer, and one the tab no longer stands for, calls nothing. A drawing's
  /// record retires the claims the sent text covers.
  sourceWriteTaken?: (token: unknown, outcome: SourceWriteOutcome) => void;
  /// What holds tab `tabId`'s board now, as a move this page asked for captures it at its send and checks it at each effect (`OwnMoveEntry.board`), or null for a tab whose life the kind keeps nothing for. A drawing's names its registered session or none, its client id, and whether its life opts in to move frames.
  moveHandle?: (tabId: string) => BoardMoveHandle | null;
  /// Whether the board of tab `tabId`'s life `lifetime` stopped for that life: nothing proved where its file went, and no later answer of a move moves it (`stoppedUnverified`).
  boardStopped?: (tabId: string, lifetime: string) => boolean;
  /// The answer of a move this page asked for that captured tab `tabId`'s opted-in board as `handle` may have moved its file, with `evidence` the answer's word of it: the board looks its file up at the path it is at, with its id, on the session `handle` names or, with none, on its life's own socket. `binds` says whether the server that answered may hold the board's id bound: false for a server whose answer names no items, which binds no id. The kind answers true where the board's lookup runs from here, begun now or already under way, which then says whether the file is still there.
  moveHinted?: (tabId: string, handle: BoardMoveHandle, evidence: "provisional" | "none", binds: boolean) => boolean;
  /// The answer of a move this page asked for takes tab `tabId`, whose opted-in board it captured as `handle`, to the destination by the legacy rekey, which keeps the board's id: every later dial of the board's life resumes that id.
  boardRekeyed?: (tabId: string, handle: BoardMoveHandle) => void;
  /// The entry of a move this page asked for that captured tab `tabId`'s board as `handle` is released with the tab where it was (`releaseEntries`): a word that the board's file went, held for that move by the session `handle` names or by the board's record (`heldByOwnMoveWith`), is asked again. The kind answers true where the board itself goes on asking about its file: its lookup still runs, or the session dialed again.
  entryReleased?: (tabId: string, handle: BoardMoveHandle) => boolean;
};

/// What holds a drawing tab's board, as a move this page asked for captures it (`LiveSessionKind.moveHandle`): its live session, opaque here, or null with none; the client id the board dials with, null before its first dial; and whether the board's life opts in to move frames (an id minted, and the life no legacy board). `ofLoad` says whether the handle is the one the tab's current load led to: its session the first the life took under that load, or no session where the life took none under it. A load reading at a move's send adopts only such a handle (`entryTab`).
export type BoardMoveHandle = { readonly session: object | null; readonly client: string | null; readonly opted: boolean; readonly ofLoad?: boolean };

/// A board as a word that its file went names it (`heldByOwnMoveWith`, `checkFileAfterRefusedAttach`): the session that heard it, or, for the board's record, the session still registered for the tab or null with none; and the board's client id.
export type BoardHolder = Pick<BoardMoveHandle, "session" | "client">;

/// How a fenced classic write was taken (`LiveSessionKind.sourceWriteTaken`).
export type SourceWriteOutcome = "written" | "unflushed";

const docSaveDelegates: DocSaveDelegate[] = [];
const docReleaseHooks: ((tabId: string, immediate: boolean, leavingPath?: boolean) => void)[] = [];
const docSavePausedQueries: ((tabId: string) => boolean)[] = [];
const docUnflushedQueries: ((tabId: string) => boolean)[] = [];
const localUnflushedQueries: ((tabId: string) => boolean)[] = [];
const docFallbackSavedHooks: ((tabId: string) => void)[] = [];
const docTookDiskHooks: ((tabId: string) => void)[] = [];
const keptPastReloadHooks: ((tabId: string) => boolean)[] = [];
const docResolvingHooks: ((path: string, out: boolean) => void)[] = [];
const ownMoveEndedHooks: ((source: string) => void)[] = [];
const diskConflictQueries: ((tabId: string) => ConflictDisk | undefined)[] = [];
const readConflictDiskHooks: ((path: string, disk: ConflictDisk) => void)[] = [];
const docResolutionHooks: ((tabId: string, answer: ResolvedText, took: ResolutionTook) => boolean)[] = [];
const bufferEndedHooks: ((tabId: string) => void)[] = [];
const bufferReplacedHooks: ((tabId: string, lifetime: string) => void)[] = [];
const classicWriteHolds: ((tabId: string, lifetime: string, saveHere: boolean) => boolean)[] = [];
/// Each kind's fence of a classic write, its two members kept as one pair, so a token goes back to the kind that made it.
const sourceWriteFences: { capture: (tabId: string, lifetime: string) => unknown; taken: (token: unknown, outcome: SourceWriteOutcome) => void }[] = [];
const moveHandleQueries: ((tabId: string) => BoardMoveHandle | null)[] = [];
const boardStopQueries: ((tabId: string, lifetime: string) => boolean)[] = [];
const moveHintHooks: ((tabId: string, handle: BoardMoveHandle, evidence: "provisional" | "none", binds: boolean) => boolean)[] = [];
const boardRekeyHooks: ((tabId: string, handle: BoardMoveHandle) => void)[] = [];
const entryReleasedHooks: ((tabId: string, handle: BoardMoveHandle) => boolean)[] = [];

/// What holds tab `tabId`'s board now (`LiveSessionKind.moveHandle`), null for a tab no kind keeps a board for.
function boardHandleOf(tabId: string): BoardMoveHandle | null {
  for (const query of moveHandleQueries) {
    const handle = query(tabId);
    if (handle !== null) return handle;
  }
  return null;
}

/// Whether two board handles name the same board: the same session object, or none, and the same client id; or no board at all.
function sameBoard(a: BoardMoveHandle | null, b: BoardMoveHandle | null): boolean {
  return a === b || (a !== null && b !== null && a.session === b.session && a.client === b.client);
}

/// The tokens the kinds fence a classic write with, each beside its kind's fence.
type SourceWriteTokens = { taken: (token: unknown, outcome: SourceWriteOutcome) => void; token: unknown }[];

/// Fence a classic write as it takes `t`'s text (`LiveSessionKind.sourceWriteCaptured`).
function fenceSourceWrite(t: FileTab): SourceWriteTokens {
  const tokens: SourceWriteTokens = [];
  for (const fence of sourceWriteFences) {
    const token = fence.capture(t.id, t.tabLifetimeId);
    if (token !== null) tokens.push({ taken: fence.taken, token });
  }
  return tokens;
}

/// The answer `outcome` of a classic write fenced with `tokens` reached `now`, the tab of the write's life at the address and renames it went to (`tabOfWrite`) holding what it was sent over: each kind is told where no load installed into the tab since the write was built, the token the classic write's own fence keeps (`classicWriteRefusal`). A load that began and installed nothing (a failed read, or one that ended with the tab's text kept) leaves the tab taking the answer over the same buffer, so the answer is told; one that installed already gave up what the kinds held for the buffer it replaced (`LiveSessionKind.bufferReplaced`), and `holdsWhatWasSentOver` passes it where it left the same tokens.
function sourceWriteTaken(tokens: SourceWriteTokens, now: FileTab, sent: SentOver, outcome: SourceWriteOutcome): void {
  if (tabInstalledLoads.get(now.id) !== sent.installed) return;
  for (const { taken, token } of tokens) taken(token, outcome);
}

/// The lives whose person's Save here is writing their tab, each with the number of such Saves: from the Save's own write until its save ends, a pass it joined or queued included (`saveMissingTabHere`).
const savesHere = new Map<string, number>();

/// Whether a live-session kind holds the classic write of `t`'s life asked for now (`LiveSessionKind.holdsClassicWrite`), told whether the person's Save here is writing it.
function liveSessionHoldsClassicWrite(t: FileTab): boolean {
  const saveHere = savesHere.has(t.tabLifetimeId);
  return classicWriteHolds.some((holds) => holds(t.id, t.tabLifetimeId, saveHere));
}

/// Tell the live-session kinds that `tabId`'s buffer ended
/// (`LiveSessionKind.bufferEnded`).
function noteBufferEnded(tabId: string): void {
  for (const hook of bufferEndedHooks) hook(tabId);
  // A board's refused attach was of the buffer that ended: its check keeps no holder past it, and the count of the sessions that took the board goes with the checks it is compared against.
  boardFileChecks.delete(tabId);
  boardTakes.delete(tabId);
  // The write a session took unflushed was of that buffer too, and its line goes with it.
  unflushedWriteLines.delete(tabId);
}

/// Tell the live-session kinds that a load's install, or a Reload's answer, replaced the buffer of `t`'s life (`LiveSessionKind.bufferReplaced`).
function noteBufferReplaced(t: FileTab): void {
  for (const hook of bufferReplacedHooks) hook(t.id, t.tabLifetimeId);
}

/// Register a live-session kind, once per sync module at ITS module load.
/// A kind answers for the tab ids it holds and defers on the rest, so the
/// members run in registration order and the first non-classic answer wins.
export function registerLiveSessionKind(kind: LiveSessionKind): void {
  docSaveDelegates.push(kind.save);
  docReleaseHooks.push(kind.release);
  docSavePausedQueries.push(kind.savePaused);
  docUnflushedQueries.push(kind.unflushed);
  if (kind.localUnflushed) localUnflushedQueries.push(kind.localUnflushed);
  docFallbackSavedHooks.push(kind.fallbackSaved);
  docTookDiskHooks.push(kind.tookDisk);
  if (kind.keptPastReload) keptPastReloadHooks.push(kind.keptPastReload);
  if (kind.resolving) docResolvingHooks.push(kind.resolving);
  if (kind.ownMoveEnded) ownMoveEndedHooks.push(kind.ownMoveEnded);
  if (kind.diskConflictAt) diskConflictQueries.push(kind.diskConflictAt);
  if (kind.readConflictDisk) readConflictDiskHooks.push(kind.readConflictDisk);
  docResolutionHooks.push(kind.tookResolution);
  if (kind.bufferEnded) bufferEndedHooks.push(kind.bufferEnded);
  if (kind.bufferReplaced) bufferReplacedHooks.push(kind.bufferReplaced);
  if (kind.holdsClassicWrite) classicWriteHolds.push(kind.holdsClassicWrite);
  if (kind.sourceWriteCaptured && kind.sourceWriteTaken) sourceWriteFences.push({ capture: kind.sourceWriteCaptured, taken: kind.sourceWriteTaken });
  if (kind.moveHandle) moveHandleQueries.push(kind.moveHandle);
  if (kind.boardStopped) boardStopQueries.push(kind.boardStopped);
  if (kind.moveHinted) moveHintHooks.push(kind.moveHinted);
  if (kind.boardRekeyed) boardRekeyHooks.push(kind.boardRekeyed);
  if (kind.entryReleased) entryReleasedHooks.push(kind.entryReleased);
}

/// Receives a file's modified time (a nanosecond token) and, when known, its
/// size, as a save or a live session last wrote or read the file on disk. A
/// null or absent token is a disk state the reporter does not know.
type SavedStatSink = (
  path: string,
  mtimeNs: string | null | undefined,
  size: number | undefined,
) => void;

const savedStatSinks = new Set<SavedStatSink>();

/// Register a reader of saved file stats; the store registers its tree patch
/// at module load. Returns the unregister function.
export function registerSavedStatSink(sink: SavedStatSink): () => void {
  savedStatSinks.add(sink);
  return () => {
    savedStatSinks.delete(sink);
  };
}

/// Report the disk state a save's answer or a live session's frame names for
/// `path`.
export function noteSavedStat(
  path: string,
  mtimeNs: string | null | undefined,
  size: number | undefined,
): void {
  for (const sink of savedStatSinks) sink(path, mtimeNs, size);
}

export function isDocUnflushed(tabId: string): boolean {
  return docUnflushedQueries.some((q) => q(tabId));
}

/// Whether `tabId`'s live session holds a change of this window's that no
/// file is known to hold (`LiveSessionKind.localUnflushed`). Reactive.
export function isLocalUnflushed(tabId: string): boolean {
  return localUnflushedQueries.some((q) => q(tabId));
}

/// Whether a save of `t` is out that can still write its text by a request
/// of its own (`writesOut`), or a save error stands on it while its text is
/// not its saved text. An error left on a tab whose text is its saved text
/// guards nothing. A save that waits on the tab's live session is neither:
/// what the session has not settled is read from the session. Reactive.
export function saveInFlightOrFailed(t: FileTab): boolean {
  return writesOut(t.tabLifetimeId).length > 0 || (t.saveError != null && t.content !== t.saved);
}

export type PumpedRisk = `replica-${ReplicaRisk}` | "missing-file" | "gone-draft" | "unchecked-file" | "save";

/// What may lose a pumped tab's text if the page went away now: its pump's terms (`replicaRisks`, prefixed `replica-`), the tab's only-copy terms of a missing, gone or unchecked file, and a copy out to another file (`save`). Empty where nothing is at risk, null where no pump holds the tab. The close's reading and the recovery copy's protection both read this one list for such a tab, before any test of the tab's other fields. Reactive.
export function pumpedTabRisks(t: FileTab): PumpedRisk[] | null {
  const replica = replicaRisks(t);
  if (replica === null) return null;
  const out: PumpedRisk[] = [];
  // A pump is bound only to a load that installed, so the tab holds a load's text here whatever its classic saved text says.
  if (holdsMissingFileText(t)) out.push("missing-file");
  if (holdsGoneDraftText(t)) out.push("gone-draft");
  if (holdsUncheckedFileText(t)) out.push("unchecked-file");
  if (writesOut(t.tabLifetimeId).length > 0) out.push("save");
  for (const risk of replica) out.push(`replica-${risk}`);
  return out;
}

/// Release a tab's live session, if any. Every registered hook runs (a
/// session module ignores tab ids it does not own). `immediate` skips the
/// remount linger: tab close, rename rekey, and file discard must detach
/// now (a detach also asks the server for a prompt flush).
export function releaseDocSessionForTab(tabId: string, immediate = false, leavingPath = false): void {
  for (const hook of docReleaseHooks) hook(tabId, immediate, leavingPath);
}

/// How many times a resolution let go of each tab's live session for the tab
/// to take a file no session holds, or a Reload's answer ended a board's
/// stop, letting go of any session the stop halted, by tab id. A load does
/// the same through `loading`, which a mounted tab's host reads to let go of
/// its session and to take another once the load ends. Such a resolution
/// changes nothing the host's eligibility reads, so the host reads this
/// count beside it.
const sessionRetakeCounts = $state<Record<string, number>>({});

/// The count above for `tabId`. Read in an effect, it re-runs the effect at
/// each such resolution.
export function sessionRetakes(tabId: string): number {
  return sessionRetakeCounts[tabId] ?? 0;
}

function noteSessionRetake(tabId: string): void {
  sessionRetakeCounts[tabId] = untrack(() => sessionRetakes(tabId)) + 1;
}

/// True while the tab's mirrored status says a live session has a channel or is inside its first connect or reconnect grace. The external-change banner and the missing-file probe stay quiet in these states. It is not the whole of who owns the tab's saves: `isDocSavePaused` is, and also asks the session itself, whose answer covers `degraded`.
export function isDocAttached(t: FileTab): boolean {
  const s = t.doc?.state;
  return s === "attached" || s === "connecting" || s === "reconnecting";
}

/// True when the classic autosave/PUT path must stay quiet for this tab: the mirrored status says a session has it (`isDocAttached`), a previous push is unresolved, or the tab's session says it holds the save. The tab carries the unresolved claim across session release and object replacement. The session is asked whatever the mirrored status reads: a drawing's holds the save while a connection outage is being retried, and a pump answers no, since its tab never reaches the classic path.
export function isDocSavePaused(t: FileTab): boolean {
  return liveSessionOwnsSaves(t) || t.unresolvedLivePush === true;
}

/// Whether the classic autosave writes `t` now: a tab with unsaved text, not loading, that no pump holds (a pump is its tab's one writer and saves nothing whole, `replicaReadingOf`) and whose save no live session holds. The app's debounce, the rearm at the end of a close's hold and the timer as it comes due all ask this. Reactive.
export function classicAutosaveDue(t: FileTab): boolean {
  return replicaReadingOf(t) === null && isDirty(t) && !isDocSavePaused(t);
}

/// Whether a live session is the writer of `t`'s text now: the mirrored
/// status says one has the tab (`isDocAttached`), or the tab's session says
/// it holds the save. A push a session that ended left unresolved pauses the
/// classic write too (`isDocSavePaused`), with no session left to own it.
function liveSessionOwnsSaves(t: FileTab): boolean {
  return isDocAttached(t) || docSavePausedQueries.some((q) => q(t.id));
}

/// Whether the pump a load of `t`'s life bound is `t`'s writer now. Only that tab's next successful load changes it. Untracked.
function pumpedLoad(t: FileTab): boolean {
  return pumpBindingOf(t) !== null;
}

/// Mirror mutator for a drawing session's status and peers writes. Called from socket callbacks (never effects); deduped so frame traffic does not wake reactive consumers spuriously.
export function setTabDocState(t: FileTab, doc: DocTabState | null): void {
  const was = t.doc?.state;
  if (doc === null) {
    if (t.doc !== undefined) t.doc = undefined;
    settleRemovalHeard(t, false);
    return;
  }
  if (t.doc && t.doc.state === doc.state && t.doc.peers === doc.peers) return;
  t.doc = doc;
  settleRemovalHeard(t, was !== "attached" && doc.state === "attached");
}

/// Single source of truth for "send this tab's content to the
/// server". Both autosave and explicit saveTab funnel through here.
/// On the write conflict, opens the conflict dialog and returns; the
/// dialog's Reload / Overwrite buttons resolve the recovery. Any other
/// refusal is thrown as a failed save.
///
/// Format-specific pre-checks live here so the gate is uniform across every save. Only a drawing is checked, since a scene that does not parse is one the canvas cannot restore. Its refusal writes nothing and sets `saveError`, not `error`: the tab keeps its editor so the text can be fixed where it was typed, and a close asks before it throws the text away, except a forced close and the window's teardown, which ask nothing of any tab. Every other text file, a `.json` among them, is written as typed, which is also how the server's document authority writes it; the JSON tree is where a `.json` that does not parse is said.
///
/// A tab's life has one save running at a time. A call made while it runs
/// marks that life to be saved again and answers with that running save, so
/// every caller's await ends where the save ends, the follow-up write
/// included, and reads the tab as the save left it; a save that fails fails
/// each of them. A save belongs to the life it started for
/// (`tabLifetimeId`): a tab reopened under the same id starts its own, whose
/// promise settles on its own write, and takes nothing of the answer to a
/// write of the life that closed.
///
/// While a close refuses the tab's writes (`closeRefusesWrite`) nothing is
/// written: a save asked for then does not run, and a pass queued behind a
/// running save writes nothing when its turn comes (`performSaveOnce`).
/// Nor is anything written while a move this page asked for takes the tab's
/// path away: the pass holds, and the autosave armed once the move ends or
/// its answer takes the tab writes the text (`ownMoveHoldsWrite`).
///
/// A tab whose load bound a pump saves through that pump alone, found by the tab's life and the load that bound it (`pumpBindingOf`) before the running save of that life is read: a classic save still running for an earlier load of the same life is that load's, and a Save of the pumped load never joins it or waits on it. Every Save asked for reaches the pump, which runs or joins its own exchanges (`savePumped`), with `beforePumpedSave` run in the turn the pump takes it.
function performSave(t: FileTab, byOp?: string, beforePumpedSave?: (t: FileTab) => void): Promise<SaveHold> {
  const pumped = untrack(() => {
    const live = tabOfLife(t);
    return live !== null && pumpedLoad(live) ? live : null;
  });
  if (pumped !== null) {
    if (closeRefusesWrite(pumped, byOp)) return Promise.resolve("held");
    return savePumped(pumped, beforePumpedSave);
  }
  // Read untracked: a save started from an effect must not make that effect
  // depend on the entry the save then writes.
  const running = untrack(() => savingTabs.get(t.tabLifetimeId));
  if (running) {
    saveAgainAfterCurrent.add(t.tabLifetimeId);
    return running;
  }
  if (closeRefusesWrite(t, byOp)) return Promise.resolve("held");
  const issue = classicSaveIssue(t);
  const run = runSave(t, issue, byOp);
  savingTabs.set(t.tabLifetimeId, run);
  classicSaveIssues.set(t.tabLifetimeId, issue);
  return run;
}

/// The tab of `t`'s life as a classic save's pass finds it now (`ClassicSaveIssue`). Read untracked, as a save started from an effect reads the tab.
function classicSaveIssue(t: FileTab): ClassicSaveIssue {
  return untrack(() => ({
    path: (tabOfLife(t) ?? t).path,
    renames: renamesFollowed(t.id),
    installed: tabInstalledLoads.get(t.id),
    replaced: tabBufferReplacements.get(t.id),
  }));
}

/// The tab of `t`'s life where it still stands where the classic save's pass `issue` found it: at the same path, with no rename followed since. A failure of that pass's write is said on this tab's save line alone. A tab closed or reopened under its id, or one a move took elsewhere, back to the same path included, holds text at another file than the one the write went to, and is told nothing of it.
function tabOfIssue(t: FileTab, issue: ClassicSaveIssue): FileTab | null {
  const live = tabOfLife(t);
  if (live === null || live.path !== issue.path) return null;
  if (renamesFollowed(live.id) !== issue.renames) return null;
  return live;
}

/// Whether a close refuses a classic write of `t`'s text now: one holds the
/// tab's writes, its barrier is up over the tab, or it discarded the tab's
/// recovery copies, which the person chose to lose with the text. The hold
/// and the barrier let the close's own attempt (`byOp`) through; a discard
/// lets nothing through. Read untracked, as a save started from an effect
/// reads it.
function closeRefusesWrite(t: FileTab, byOp?: string): boolean {
  if (writeHeldByClose(t, byOp) || isWriteFenced(t.tabLifetimeId)) return true;
  return untrack(() => closeBarrierRefuses({ lifetimes: [t.tabLifetimeId] }, byOp));
}

/// Whether a close refuses a classic write of `t`'s text as its request is about to go out, the write having been admitted before (`classicWriteAdmitted`). As `closeRefusesWrite`, except that the hold of a close whose drain is waiting on the tab's running save lets the request out (`drainWaitsOnSaves`): a write admitted under a hold is refused before it is built, so one that meets a hold here began before that close held the tab, which is the save the drain waits for. A barrier and a discard refuse it whatever waits.
function closeRefusesSend(t: FileTab, byOp?: string): boolean {
  if (untrack(() => classicWriteSuspended(t.tabLifetimeId, byOp, drainsWaitingOnSaves))) return true;
  if (isWriteFenced(t.tabLifetimeId)) return true;
  return untrack(() => closeBarrierRefuses({ lifetimes: [t.tabLifetimeId] }, byOp));
}

/// The tab the layout holds for the life `t` is of: null once that life
/// closed, also where a tab reopened under its id since, which is another
/// life. A move keeps the life and replaces the object, so what is applied
/// to a tab after an await is applied to this one.
function tabOfLife(t: FileTab): FileTab | null {
  const now = liveFileTabById(t.id);
  return now !== null && now.tabLifetimeId === t.tabLifetimeId ? now : null;
}

/// Why a save's last pass left the buffer unwritten without a reason on the tab's save line: a live session refused the buffer, the session's connection outage paused the save, a close holds the tab's writes, or a move this page asked for is taking the tab's path away (`ownMoveHoldsWrite`). "unsettled": a pump did not answer its Save as saved, whatever its reading says of the text; the session says why on the save line.
type SaveHold = "refused" | "paused" | "held" | "moving" | "unsettled" | "unproved" | null;

async function runSave(t: FileTab, issue: ClassicSaveIssue, byOp?: string): Promise<SaveHold> {
  const lifetime = t.tabLifetimeId;
  savingTabActivity[lifetime] = true;
  try {
    let held: SaveHold;
    do {
      saveAgainAfterCurrent.delete(lifetime);
      // Each pass writes the tab as it is when the pass begins: for a queued pass, a load or a resolution since the last one may have replaced its buffer.
      Object.assign(issue, classicSaveIssue(t));
      // A pass queued behind a close's own attempt is not the close's: it
      // writes nothing while the close holds the tab (`performSaveOnce`).
      held = await performSaveOnce(t, byOp);
      byOp = undefined;
      // A queued pass runs only for the tab's same life while it is open: a
      // tab closed meanwhile, or reopened as a new life, takes no write of
      // the text the closed life held.
    } while (saveAgainAfterCurrent.has(lifetime) && queuedPassRuns(t));
    return held;
  } finally {
    savingTabs.delete(lifetime);
    classicSaveIssues.delete(lifetime);
    delete savingTabActivity[lifetime];
    saveAgainAfterCurrent.delete(lifetime);
  }
}

/// Whether a pass queued behind a classic save of `t`'s life runs: the tab of that life is open, holds unsaved text, and no later load made a pump its writer. Such a pass was asked of the classic writer of an earlier load; the pump takes each Save asked of it itself (`performSave`).
function queuedPassRuns(t: FileTab): boolean {
  const now = tabOfLife(t);
  return now !== null && isDirty(now) && !pumpedLoad(now);
}

/// A Save of a pumped tab, asked of its live session, which hands it to the tab's pump; nothing here writes the text by a request of its own. Only the pump's answer that it saved is null; every other answer, or none, is "unsettled", whatever the pump's reading says. `beforeSave` runs in the turn the pump takes the Save (`DocSaveDelegate`).
async function savePumped(t: FileTab, beforeSave?: (t: FileTab) => void): Promise<SaveHold> {
  if (t.loading) {
    t.error = "file is still loading";
    return null;
  }
  for (const delegate of docSaveDelegates) {
    const r = await delegate(t, beforeSave === undefined ? undefined : () => beforeSave(t));
    if (r === "classic") continue;
    if (r === "refused") return "refused";
    if (r !== "saved" && r !== "unproved") break;
    const live = tabOfLife(t);
    if (live !== null) live.error = null;
    return r === "saved" ? null : "unproved";
  }
  return "unsettled";
}

async function performSaveOnce(t: FileTab, byOp?: string): Promise<SaveHold> {
  if (t.loading) {
    t.error = "file is still loading";
    return null;
  }
  // A tab that mirrors a live session asks it first, in whatever state
  // the session is: the mirror is on the tab from the session's first
  // turn to its release. While the session owns the tab's saves,
  // confirmed edits are already on the authority, so "save" means "flush
  // to disk", never a PUT (the ConflictModal is unreachable while
  // attached). Delegates run in registration order; "classic" means "not
  // mine to answer, ask the next one", which a session that has stopped
  // owning saves also answers for a buffer the classic path may write.
  //
  // A drawing's flush failure degrades its session, stops its pump and
  // waits a finite time for any in-flight push. An unresolved result
  // retains the buffer and reason; a positive answer permits the classic
  // path below with its latest flush token, and a successful classic
  // save then heals the session through the fallback-saved hook.
  //
  // A refusal holds a buffer that is not the tab's to write, whether or
  // not the session owns saves: nothing is written, and a session that
  // is still the tab's keeps its reason on the save line.
  //
  // Whether a session holds the tab's save is the registry's to say, by
  // the tab's id: the handed object can lack the mirror of one, as an
  // object a move has since replaced in the layout does. A tab with neither
  // a mirror nor a session that holds its save has no delegate to wait on.
  if (t.doc !== undefined || docSavePausedQueries.some((q) => q(t.id))) {
    // Until the session answers, the save is the session's.
    savesWithSession.add(t.tabLifetimeId);
    const saveHere = savesHere.has(t.tabLifetimeId);
    try {
      for (const delegate of docSaveDelegates) {
        const r = await delegate(t, undefined, saveHere);
        if (r === "classic") continue;
        // The delegate can wait for seconds. Its answer is the tab's only
        // while the life it was asked for is open: a tab closed meanwhile, or
        // reopened under the same id, takes none of it.
        if (r === "saved" || r === "unproved") {
          const live = tabOfLife(t);
          if (live !== null) {
            live.error = null;
            clearUnresolvedLiveSave(live);
          }
          return r === "saved" ? null : "unproved";
        }
        if (r === "unresolved") {
          const live = tabOfLife(t);
          if (live !== null) withholdUnresolvedLiveSave(live);
          return null;
        }
        if (r === "refused") return "refused";
        break;
      }
    } finally {
      savesWithSession.delete(t.tabLifetimeId);
    }
  }
  // Everything below reads and writes the tab the layout holds NOW. The
  // delegate above can await for seconds, and any move in that window
  // replaces the tab object: the suppression gate would read a mirror
  // nothing updates any more, and the CAS token would be stamped where
  // the next save cannot find it.
  //
  // A tab closed in that window is written by nothing: the object handed in
  // is all that is left of it, its session went with it, and its text is
  // what the person closed. Nor is a tab reopened under its id, another
  // life whose text this save was never asked for.
  const live = tabOfLife(t);
  if (live === null) return null;
  // A load that started while the delegate waited is the person's choice of
  // the file's text: the buffer is the load's, not the text the save was
  // asked for, and nothing is written.
  if (live.loading) return null;
  // A save asked for before a close began refusing the tab's writes writes nothing once it refuses them. The request below is checked once more after its base is hashed, just before it goes out (`classicWriteAdmitted`).
  if (closeRefusesWrite(live, byOp)) return "held";
  // A move this page asked for is taking the tab's path away: nothing is hashed, sent or marked, the tab keeps its text unsaved, and its text is written once the move ends or its answer takes the tab (`ownMoveHoldsWrite`).
  if (ownMoveHoldsWrite(live)) return "moving";
  // A live-session kind holds every classic write of the tab's life, with a session or none: nothing is hashed, sent or marked, and the tab keeps its text unsaved.
  if (liveSessionHoldsClassicWrite(live)) return "refused";
  // The gate every classic write of a tab's text passes. A drawing's session holds it while a dead-server outage is still being retried: a classic PUT would hit the same unreachable server, and the edits live in the buffer (and editorBuffer) for the reattach diff-push; a reachable degraded drawing may PUT only after its prior push has a known outcome. A push a session that ended left with no answer holds it too.
  //
  // A push in doubt says why on the save line and leaves the tab unsaved. An outage's pause says nothing here.
  if (isDocSavePaused(live)) {
    if (live.unresolvedLivePush) withholdUnresolvedLiveSave(live);
    return "paused";
  }
  // A drawing's buffer must parse: a source-mode typo would otherwise
  // write a scene the canvas then refuses to restore.
  if (isExcalidraw(live.path)) {
    const reason = validateJsonBuffer(live.content);
    // A pass clears the reason at once, since the text parses, so a save
    // that then meets a conflict keeps no reason the text no longer has.
    // The hold stays until the write below lands.
    live.saveError = reason === null ? null : `${DRAWING_PARSE_FAILURE_PREFIX}${reason})`;
    if (reason !== null) {
      live.refusedUnwritten = true;
      return null;
    }
  }
  const path = live.path;
  const sourceContent = live.content;
  // Hashing, CSRF hydration and a draft's retry may all yield. A pick
  // made while they wait is absent from this body and must survive it.
  const fenced = fenceSourceWrite(live);
  const stripOnSave = editorToolsPrefs.stripTrailingWhitespaceOnSave;
  // The write sends the stripped text, which the tab takes once the write lands: a write that fails changes nothing in the tab.
  const content = stripOnSave ? stripTrailingWhitespaceText(sourceContent) : sourceContent;
  const expectedMtimeNs = live.savedMtimeNs ?? null;
  const expectedMtime = live.savedMtime;
  const authorityVersion = live.authorityVersion ?? null;
  const authorityEpoch = live.authorityEpoch ?? null;
  // The tab's saved text, which the write names as the text it is based on,
  // hashed: the token is a timestamp, and a change to the file can keep it.
  // That text is what the tab's last load or accepted save left it, or what
  // the accepted save of another tab on the same file mirrored into it
  // (`mirrorToSiblings`). The mirror writes the text and not the token: on
  // the standalone surface a mirrored tab's save is still refused by its
  // older token wherever the other tab's write moved the file's time, and a
  // workspace's route takes a write whose base is the file's text whatever
  // time it names. Nothing is handed where nothing was loaded (the tab holds
  // no token and no session's version), for a write under Overwrite's choice,
  // or for a drawing in a workspace window, from which the route expects no
  // hash.
  const overwriting = overwritePending.get(live.tabLifetimeId);
  const holdsToken = expectedMtimeNs !== null || expectedMtime !== null;
  const hashable = !overwriting && (usesStandaloneFiles() || !isExcalidraw(path));
  // A tab that holds a live session's version and no file time read the text
  // that session held where it held none, or took the version a session's
  // 503 write_unflushed named for the tab's own text. It names that text by
  // its hash with the version and object: a session judges the hash against
  // its own text, whatever file time it holds by then, and where no session
  // holds the path any more the files route judges it against the file, so
  // the file's own text takes the write and any other text, or no file, is
  // the write conflict. It does not create only, which a session refuses
  // whatever the write names. A tab already create-only stays so, as Save
  // here's write over a file that went must create it.
  const namesVersionBase = !holdsToken && authorityVersion !== null && hashable && live.createOnly !== true;
  // Any other write that holds no token for the file can name nothing of the
  // file it would replace, so it writes by Save here's rule whatever asks for
  // it (a close's save before it asks, Cmd+S, autosave, Overwrite of a refusal
  // that named no file time) and whether or not the tab is still missing its
  // file: create only, so a file that is there is met as the write conflict,
  // not replaced, and the tab stays create-only past it. Only Overwrite of a
  // refusal that named the file's time writes over a file, by that time, and
  // Overwrite of a refusal a live session made, which named the version of
  // the text it holds and no file time (the session holds none to name): the
  // write names that version, which says what it replaces, and a session
  // refuses every create only, so asking for one would refuse it for good.
  //
  // A tab that holds a token names the file by it and by its base, as any
  // save does, whatever its create-only reads (a Save here the gate held
  // keeps the tokens a later session judges the held push by). Create only
  // asks for an absent file and a token or a base hash names a file's, so a
  // write that carried both is one no file can meet: it is refused where the
  // tab's own file is there, and where none is.
  const overSession = overwriting && !holdsToken && authorityVersion !== null;
  const creating = !holdsToken && !overSession && !namesVersionBase;
  if (creating) live.createOnly = true;
  const loadedText = (holdsToken || namesVersionBase) && hashable ? live.saved : null;
  // What the tab holds as the request goes out. The answer is the tab's to
  // take only while the tab still holds it (`holdsWhatWasSentOver`).
  const sentOver: SentOver = {
    lifetime: live.tabLifetimeId,
    path,
    renames: renamesFollowed(live.id),
    saved: live.saved,
    mtimeNs: expectedMtimeNs,
    mtime: expectedMtime,
    version: authorityVersion,
    epoch: authorityEpoch,
    missing: live.fileMissing !== null,
    loads: tabLoadVersions.get(live.id),
    installed: tabInstalledLoads.get(live.id),
    replaced: tabBufferReplacements.get(live.id),
  };
  // Out from here to its answer, for a tab that opens on the path meanwhile.
  // The answer is noted in the turn that takes it, taken or refused, so the
  // save's own steps come no later for it.
  classicWritesOut[path] = (untrack(() => classicWritesOut[path]) ?? 0) + 1;
  let out = true;
  let sent = false;
  // Why the request was last refused as it was about to go out, set by `admitted` below.
  let refusal = null as ClassicWriteRefusal;
  const writeAnswered = (): void => {
    if (!out) return;
    out = false;
    if (sent) classicRequestsSent.delete(live.tabLifetimeId);
    const left = (untrack(() => classicWritesOut[path]) ?? 1) - 1;
    if (left > 0) classicWritesOut[path] = left;
    else delete classicWritesOut[path];
  };
  try {
    // The loaded text is an argument only of a save that has one, and the
    // create only of one that asks for it, so every other save is the same
    // request on both surfaces. The id of the session object is an argument
    // only of a save that holds one: it names the object the version was
    // read from, and a tab that holds none sends the request a server that
    // names no object expects.
    // A stale answer to a draft's write is decided by the drafts list, as
    // its read is. The list takes a round trip, so its one retry is sent
    // only where the first write still would be: the tab's same life is
    // open, no live session took its saves, and no close refuses its writes.
    //
    // Each request goes out only while it is still the tab's classic write of the load it was built over, checked once its base is hashed, just before it is sent (`classicWriteAdmitted`).
    const admitted = (): boolean => {
      refusal = classicWriteRefusal(live, path, sentOver, byOp);
      if (refusal !== null) return false;
      sent = true;
      classicRequestsSent.add(live.tabLifetimeId);
      return true;
    };
    const r = await decidingStale(path, () => admittedWrite(admitted, () =>
      creating
        ? api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion, loadedText, authorityEpoch, true)
        : authorityEpoch !== null
          ? api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion, loadedText, authorityEpoch)
          : loadedText === null
            ? api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion)
            : api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion, loadedText)),
      () => {
        const now = tabOfLife(live);
        return now !== null && !isDocSavePaused(now) && !closeRefusesWrite(now, byOp);
      },
    );
    writeAnswered();
    // Resolved again: the write is the second await a move can land in. The
    // answer is of the file at the path the write went to, and only the tab
    // of the write's life that still stands there takes any of it
    // (`tabOfWrite`). A tab closed meanwhile, reopened under the same id as a
    // new life, or that a rename or a promotion moved off that path, back to
    // it included, takes none of it, since what it names (the saved text, the
    // token, the end of the mark) is of that path's file as the write found
    // it and says nothing of the one the tab holds text for now: the tab
    // keeps its text, base and mark, reads unsaved, and its next save writes
    // its own path. Nor is the answer handed on: no other tab at the path
    // takes the sent text, and the tree takes no time from it, since the file
    // at that path may since have moved with the tab or be another one put
    // there, and a write of a tab that no longer stands there settles only
    // its own bookkeeping.
    const done = tabOfWrite(live.id, sentOver);
    if (done === null) {
      // An Overwrite's choice this write was made under is answered, and the
      // tab goes on naming the base its text descends from: its next save
      // names that base at its own path, and the file there decides it, never
      // the choice's token alone. A tab of the same life that left the path
      // is told where the save went; one closed, reopened, or back at the
      // path by a later move is told nothing, as a failure tells it nothing.
      const moved = tabOfLife(live);
      if (answerOverwrite(overwriting) && moved !== null && moved.path !== path) {
        notify(`The save went to ${path}, which the tab left for ${moved.path} while it saved. The tab keeps its text, unsaved at ${moved.path}.`);
      }
      return null;
    }
    // A newer Overwrite's choice owns the tab's next write, and the tab takes nothing of an answer to an older one. The write did reach the tab's file, so the file's entry in the tree takes its time.
    if (!answerOverwrite(overwriting)) {
      noteSavedStat(
        path,
        r.mtime_ns,
        r.authority_version == null ? new TextEncoder().encode(content).byteLength : undefined,
      );
      return null;
    }
    // The answer is of the buffer the write was sent over. A tab that holds
    // another when it arrives takes none of it, and no other tab on the path
    // is handed the sent text from it: what the answer names is older or
    // newer than what the tab has read since, and nothing here can say
    // which. The write did reach the path, so the file's entry in the tree
    // takes its time, and an Overwrite's choice it was made under is
    // answered.
    if (!holdsWhatWasSentOver(done, sentOver)) {
      noteSavedStat(
        path,
        r.mtime_ns,
        r.authority_version == null ? new TextEncoder().encode(content).byteLength : undefined,
      );
      return null;
    }
    // A hub's text is written through the hub alone: a tab that holds one keeps its text, and reads unsaved against the stripped text the file holds.
    if (stripOnSave && content !== sourceContent && done.content === sourceContent && !hubHoldsText(done)) {
      done.content = content;
    }
    done.saved = content;
    done.savedMtime = r.mtime ?? null;
    done.savedMtimeNs = r.mtime_ns ?? null;
    done.authorityVersion = r.authority_version ?? null;
    done.authorityEpoch = r.authority_epoch ?? null;
    done.diskConflicted = r.disk_conflicted ?? false;
    done.diskConflictMtimeNs = undefined;
    done.diskConflictSide = undefined;
    done.error = null;
    done.refusedUnwritten = false;
    done.unresolvedLivePush = false;
    // A board stopped for its life since the write was admitted keeps the stop's line and the tab's unsaved mark: the stop is newer than the write's admission, and only the person's Reload or a reopen ends it.
    if (!boardStopStands(done)) endUnsavedMark(done, "classic-save");
    done.fileMissing = null;
    // The saved text is the file's again, whichever write this is.
    overwritePending.delete(done.tabLifetimeId);
    // An answer that names the file's time gives the tab a token.
    if (namesFileTime(r)) done.createOnly = false;
    // So a prompt for this tab has nothing left to ask. One can be open
    // here: a prompt nobody answered stays open while the tab's later saves
    // run.
    if (conflictDialog.tabId === done.id) dismissConflict();
    mirrorToSiblings(path, content, done.id);
    // An answer with no authority version comes from the disk path, which
    // writes the body as sent. A live session that takes the write stores
    // it in its own file form, so that answer names the time alone.
    noteSavedStat(
      path,
      r.mtime_ns,
      r.authority_version == null ? new TextEncoder().encode(content).byteLength : undefined,
    );
    // In this turn, before the save's end lets a live session be taken for the tab again.
    sourceWriteTaken(fenced, done, sentOver, "written");
    for (const hook of docFallbackSavedHooks) hook(done.id);
    return null;
  } catch (e) {
    writeAnswered();
    // The tab a refusal of the write is of, as for its answer: only the tab of the write's life that still stands at the path it went to (`tabOfWrite`). Any other tab, or none, takes nothing of it but the end of the Overwrite's choice it answered: no prompt, mark, base or save line.
    const current = tabOfWrite(live.id, sentOver);
    // Nothing was sent, and the tab is another writer's or another load's now, or a move this page asked for is taking its path away, which writes the text once it ends (`ownMoveHoldsWrite`): it is left as it is.
    if (e instanceof WriteNotAdmittedError) return refusal === "moving" ? "moving" : null;
    // A request that went out for a tab that no longer stands where it went settles the Overwrite's choice it carried, whatever its outcome: a refusal, a plain failure, a session's unflushed write naming no version, or no answer. That tab's next save names the base its text descends from, at the path it is at now, and the file there decides it, never the choice's token alone.
    if (current === null) answerOverwrite(overwriting);
    if (
      e instanceof ApiError &&
      (e.status === 409 || e.status === 428) &&
      apiErrorCode(e) === "write_conflict"
    ) {
      // A tab closed or reopened as a new life meanwhile, or moved off the
      // path, is asked nothing, and takes no Overwrite's choice this refusal
      // answered.
      if (!answerOverwrite(overwriting) || current === null) return null;
      // The refusal is of the buffer the write was sent over. A tab that
      // holds another when it arrives is asked nothing and marked by nothing
      // of it: its next save names what it holds, and the file decides that
      // one. An Overwrite's choice the write was made under is answered.
      if (!holdsWhatWasSentOver(current, sentOver)) return null;
      if (current.saveError?.startsWith(CLASSIC_SAVE_FAILURE_PREFIX)) {
        current.saveError = null;
      }
      // A conflict answered to a write built under the choice ends it, and
      // the prompt below asks again. The refusal of a write built before the
      // click answers nothing of a choice that stands and opens no prompt:
      // the write that follows is Overwrite's and its own answer decides.
      // Where none follows (the buffer is the saved text again, or the tab
      // loads), nothing is said and the choice stands.
      if (overwritePending.has(current.tabLifetimeId)) return null;
      const data = e.data as WriteConflictBody | null;
      // A refusal for a file that is gone is not an external edit: the tab
      // says the file was moved or deleted and keeps the buffer, and no
      // prompt asks to reload a file that has nothing to read.
      const askedGone = fileAsked(current, path);
      const fileGone = await writeMetFileGone(path, data);
      // The read took a round trip: a tab closed in it, or reopened under the same id, is marked by nothing of the refusal and asked nothing, and so is one that left the path, took another load or a pump as its writer, or that a close froze (`classicWriteAdmitted`): the refusal is of a write that tab would not send now.
      const asked = tabOfLife(live);
      if (asked === null || !classicWriteAdmitted(asked, path, sentOver, byOp)) return null;
      if (fileGone) {
        // The read was of the path the write went to: a tab a move took from
        // it meanwhile is not missing the file it went with.
        if (noFileReadSaysGone(askedGone) && !asked.fileMissing) markTabFileMissing(asked.id);
        return null;
      }
      // A create only refused: a file took the name. The tab is no longer
      // missing its file; it meets that one as the write conflict below.
      if (creating) asked.fileMissing = null;
      // A close's own attempt opens no dialog: the tab stays unsaved with the
      // conflict on its save line, and the close's question names it.
      if (byOp !== undefined) {
        asked.saveError = WRITE_CONFLICT_ON_CLOSE;
        unflushedWriteLines.delete(asked.id);
        return null;
      }
      showConflict({
        tabId: live.id,
        path: live.path,
        currentMtime: data?.current_mtime ?? null,
        currentMtimeNs: data?.current_mtime_ns ?? null,
        currentAuthorityVersion: data?.current_authority_version ?? null,
        currentAuthorityEpoch: data?.current_authority_epoch ?? null,
        diskConflicted: data?.disk_conflicted ?? false,
        // The disk side the session's conflict holds, as the refusal named it
        // by its time and its name: the dialog's Overwrite decides over that.
        diskMtimeNs: data?.disk_conflicted ? data.conflict_disk_mtime_ns : undefined,
        diskSide: data?.disk_conflicted ? data.conflict_disk_side : undefined,
      });
      return null;
    }
    // A live session took the write and could not write the file (503
    // write_unflushed): it holds the sent text at the version it names. The
    // tab names that text and version as its base, so its next save does not
    // meet its own write as the conflict, and stays marked unsaved, as the
    // file lacks the text. The save still failed, which the caller says. A
    // tab that holds another buffer than the one the write was sent over
    // names nothing of the answer.
    if (e instanceof ApiError && e.status === 503 && apiErrorCode(e) === "write_unflushed") {
      const data = e.data as { authority_version?: number | null; authority_epoch?: string | null } | null;
      // Without a version the tab has no new base, and where the tab still
      // stands where the write went the choice applies to its retry.
      if (typeof data?.authority_version !== "number") throw e;
      // A moved or reopened tab keeps its own base, and its choice was
      // settled above.
      if (current !== null && holdsWhatWasSentOver(current, sentOver) && answerOverwrite(overwriting)) {
        current.saved = content;
        current.authorityVersion = data.authority_version;
        current.authorityEpoch = data.authority_epoch ?? null;
        current.unresolvedLiveSave = true;
        // The session holds the path and the tab's text at that version: a
        // create only, which a session refuses whatever it names, would meet
        // the tab's own write. The tab names that text by its version and
        // object from here, which stands in for the token it lacks.
        current.createOnly = false;
        // The session holds the sent text, which is the tab's saved text now,
        // so once the save ends nothing holds a session back: what the write
        // covers is taken in this turn, before the throw ends the save.
        sourceWriteTaken(fenced, current, sentOver, "unflushed");
        // The failure the caller says of this write is this write's line,
        // which the flush that ends the mark takes off (`endUnsavedMark`).
        unflushedWriteLines.set(current.id, { lifetime: current.tabLifetimeId, error: e, line: null });
      }
    }
    // The draft is gone: the tab holds the only copy of what was typed, and
    // says so the way a tab whose file vanished does. A tab closed since has
    // no text left to say it of, one reopened under the same id is another
    // life, and one that left the path is at another file, which the answer
    // says nothing of.
    if (e instanceof DraftGoneError) {
      if (current !== null) markFileMissing(current);
    }
    // Any other failure is thrown to the caller, which says it on the save
    // line only of a tab that still stands where its pass found it
    // (`tabOfIssue`).
    throw e;
  }
}

/// What a tab holds as a classic write of its text goes out: the life it is of, the path the write goes to and the renames it has followed, the base it names (the saved text, the file's time, a session's version and object), whether it is missing its file, the count of its loads, and the load whose text it holds (`tabInstalledLoads`).
type SentOver = {
  lifetime: string;
  path: string;
  renames: number;
  saved: string;
  mtimeNs: string | null;
  mtime: number | null;
  version: number | null;
  epoch: string | null;
  missing: boolean;
  loads: number | undefined;
  installed: number | undefined;
  replaced: number | undefined;
};

/// How many times a resolution's answer has replaced each tab's buffer, by
/// tab id. Such an install runs no load, so the count of loads does not
/// tell it, and it can put back the very saved text and token a write was
/// sent over.
const tabBufferReplacements = new Map<string, number>();

/// How many times a resolution's answer has replaced tab `tabId`'s buffer (`tabBufferReplacements`), undefined before the first. A read of the tab's file asked before such an install says nothing of the text the person chose there, which neither `tabLoadOf` nor `tabInstalledLoadOf` tells.
export function tabBufferReplacementsOf(tabId: string): number | undefined {
  return tabBufferReplacements.get(tabId);
}

/// Whether `now` still holds the buffer a classic write was sent over, so
/// that write's answer is this tab's to take: its saved text, token and
/// version, the end of its marks and of its missing state. The request takes
/// a round trip, and the tab is not held for it.
///
/// It does not where the tab is loading, whose buffer is its load's; where
/// its saved text is another, which a load's install, a resolution, another
/// tab's save or a session put there; where a resolution's answer replaced
/// the buffer since, whatever text and token it put there, as the person's
/// choice of that text over the one the write carried; where it went missing
/// after the request went out, which the answer to a write sent before that
/// cannot take back; or where a load that began after it left the tab
/// another token or version, which is a read of the file installed over the
/// same saved text.
///
/// The token and the version alone say nothing: the frames of the write
/// itself move them before its answer where a drawing's session still has a
/// socket, and so does an Overwrite chosen while the request is out.
///
/// Nor does a tab whose load since bound a pump, whatever tokens that load left: the pump is its one writer, and its saved text and tokens are the pump's load's, never a classic answer's.
function holdsWhatWasSentOver(now: FileTab, sent: SentOver): boolean {
  if (now.loading || pumpedLoad(now)) return false;
  if (now.saved !== sent.saved) return false;
  if (tabBufferReplacements.get(now.id) !== sent.replaced) return false;
  if (now.fileMissing !== null && !sent.missing) return false;
  if (tabLoadVersions.get(now.id) === sent.loads) return true;
  return (now.savedMtimeNs ?? null) === sent.mtimeNs && now.savedMtime === sent.mtime &&
    (now.authorityVersion ?? null) === sent.version && (now.authorityEpoch ?? null) === sent.epoch;
}

/// Whether a classic write of `live`'s text at `path`, built over `sent`, may still go out (`classicWriteRefusal`). Asked just before the request is sent, after its base is hashed, and again before a write conflict's refusal is taken.
function classicWriteAdmitted(live: FileTab, path: string, sent: SentOver, byOp?: string): boolean {
  return classicWriteRefusal(live, path, sent, byOp) === null;
}

/// Why a classic write may not go out now: "moving" where a move this page asked for is taking the tab's path away (`ownMoveHoldsWrite`), "refused" for any other reason, null where it may.
type ClassicWriteRefusal = "moving" | "refused" | null;

/// Why a classic write of `live`'s text at `path`, built over `sent`, may not go out now, or null where it may: the tab of that life is open at that path with no rename followed since the write was built, back to the same path included, no move this page asked for is taking that path away (`ownMoveHoldsWrite`), no live-session kind holds the life's classic writes (`liveSessionHoldsClassicWrite`), no close refuses its request (`closeRefusesSend`), and it still holds the load the write was built over and its base, with no load reading and no pump bound since (`holdsWhatWasSentOver`). A move that ended while the base was hashed has left the tab at another file than the one the write names, even at the same path. Any load installed since ends the write, whatever text and tokens it left: a Reload of a file that had not changed is the person's choice to give up the text the write carries. A read that failed installed nothing, so the write goes on over the buffer it left.
function classicWriteRefusal(live: FileTab, path: string, sent: SentOver, byOp?: string): ClassicWriteRefusal {
  const now = tabOfLife(live);
  if (now === null || now.path !== path) return "refused";
  if (renamesFollowed(now.id) !== sent.renames) return "refused";
  if (ownMoveHoldsWrite(now)) return "moving";
  if (liveSessionHoldsClassicWrite(now)) return "refused";
  if (closeRefusesSend(now, byOp)) return "refused";
  if (tabInstalledLoads.get(now.id) !== sent.installed) return "refused";
  return holdsWhatWasSentOver(now, sent) ? null : "refused";
}

/// The tab a classic write's answer or refusal is of: the tab of the life the write was sent for, still at the path it went to with the renames it had followed then (`SentOver`). Null where that life closed, a tab reopened under the id is another life, or the tab left that path, back to it by later moves included: the answer is of the file the write went to, and such a tab holds text for another.
function tabOfWrite(tabId: string, sent: SentOver): FileTab | null {
  const now = liveFileTabById(tabId);
  if (now === null || now.tabLifetimeId !== sent.lifetime) return null;
  if (now.path !== sent.path) return null;
  if (renamesFollowed(tabId) !== sent.renames) return null;
  return now;
}

/// The body of a write refused as the write conflict.
type WriteConflictBody = {
  current_mtime?: number | null;
  current_mtime_ns?: string | null;
  current_authority_version?: number | null;
  current_authority_epoch?: string | null;
  disk_conflicted?: boolean;
  /// The disk's file time the session's conflict holds, where a session
  /// refused the write because it holds one: null for a gone side.
  conflict_disk_mtime_ns?: string | null;
  /// That disk side's name, beside its time.
  conflict_disk_side?: string;
};

/// Whether a write refused as the write conflict met its file gone. The
/// server answers a conditional write to a missing file under a live root
/// with the conflict, and its body names the time on disk as null (it sends
/// `current_mtime` on every refusal, null when the file has none). A read of
/// the path then confirms the file is not there. A file that is back by the
/// read, or a read that fails another way, is an external edit.
async function writeMetFileGone(path: string, data: WriteConflictBody | null): Promise<boolean> {
  if (data === null || data.current_mtime !== null || data.current_mtime_ns != null) return false;
  if (data.current_authority_version != null || data.disk_conflicted) return false;
  try {
    await api.read(path);
    return false;
  } catch (e) {
    return isMissingFileError(e);
  }
}

/// Return null when `src` parses as JSON, otherwise the
/// JSON.parse error message. An empty / whitespace-only buffer is
/// accepted: a fresh file the user has not yet typed into is allowed
/// to round-trip empty.
function validateJsonBuffer(src: string): string | null {
  if (src.trim() === "") return null;
  try {
    JSON.parse(src);
    return null;
  } catch (e) {
    return (e as Error).message;
  }
}

/// Schedule (or reschedule) a save for `tab` in `pane`. Multiple
/// rapid calls coalesce: only the last one's timer fires. One that comes
/// due while a close holds the tab's writes writes nothing (`performSave`),
/// and the close's end arms one again for a tab that stays with a change to
/// save.
export function scheduleAutosave(paneId: string, tabId: string): void {
  const existing = autosaveTimers.get(tabId);
  if (existing) clearTimeout(existing);
  const timer = setTimeout(async () => {
    autosaveTimers.delete(tabId);
    const node = layout.nodes[paneId];
    if (!node || node.kind !== "leaf") return;
    const found = findTabInPane(node, tabId);
    const t = found?.tab.kind === "file" ? found.tab : undefined;
    if (!t) return;
    // A tab whose pump or live session holds its save writes nothing here: that writer saves it. The autosave effect already skips such a tab; this re-check covers a change in the debounce window between schedule and fire, a load that bound a pump included.
    if (!classicAutosaveDue(t)) return;
    let issue = classicSaveIssue(t);
    try {
      const saving = performSave(t);
      // The classic save of the tab's life that runs once this one started or joined it, in this turn: a failure is of that save's pass (`ClassicSaveIssue`).
      issue = classicSaveIssues.get(t.tabLifetimeId) ?? issue;
      await saving;
    } catch (e) {
      // The save took a turn or more, so the object `t` is not necessarily
      // the one the layout holds any more; a message written on the old one
      // is never shown. A tab reopened under the same id meanwhile is another
      // life, and one a move took elsewhere, back to the same path included,
      // holds text for another file: the failure is said to neither.
      const live = tabOfIssue(t, issue);
      if (live !== null) sayClassicSaveFailure(live, e);
    }
  }, AUTOSAVE_DEBOUNCE_MS);
  autosaveTimers.set(tabId, timer);
}

/// After a save, sync the new content into every other tab pointing
/// at the same path so the duplicate views don't drift. Skip tabs
/// that have their own dirty buffer (they have local edits the
/// user hasn't saved yet, and overwriting would silently destroy
/// work). Those stay divergent and the user can resolve manually;
/// the dirty dot already signals the divergence.
function mirrorToSiblings(path: string, content: string, originId: string): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const sib of allPaneTabs(node)) {
      if (sib.kind !== "file") continue;
      if (sib.id === originId) continue;
      if (sib.path !== path) continue;
      // A pumped sibling takes the file's text from its server alone.
      if (replicaReadingOf(sib) !== null) continue;
      // A loading tab's buffer is its load's: the install replaces it in one
      // step, and a read that fails leaves it as it was, which a mirror
      // written meanwhile would not be.
      if (sib.loading) continue;
      // Honor an unsaved buffer in the sibling; don't clobber.
      if (holdsUnsavedText(sib)) continue;
      // A sibling whose file was gone holds text that may be its only copy.
      // Where this save wrote other text, the file is back under that text:
      // the sibling keeps it, no longer missing the file and marked unsaved
      // (`fileBackUnderText`), so its save meets this file as the conflict.
      if ((holdsMissingFileText(sib) || holdsGoneDraftText(sib)) && sib.content !== content) {
        sib.fileMissing = null;
        sib.error = null;
        withholdLiveSave(sib, FILE_BACK_REASON);
        continue;
      }
      // Attached siblings get their sync as authority updates; a mirror write here would fork them from the scene their session confirmed.
      if (isDocAttached(sib)) continue;
      // A text tab whose classic write is held takes nothing here either: what the classic path may not write to the server it does not write into the editor. A drawing keeps the rule above alone.
      if (!isExcalidraw(sib.path) && isDocSavePaused(sib)) continue;
      sib.saved = content;
      // A hub's text is written through the hub alone: a sibling that holds one keeps its text.
      if (!hubHoldsText(sib)) sib.content = content;
      sib.error = null;
      sib.fileMissing = null;
    }
  }
}

export function isMissingFileError(e: unknown): boolean {
  // An answer with a status says by it: a refusal whose words happen to say
  // "not found" (an access policy's, say) is not a missing file. Only an
  // error that came in a stream's frame (status 0) or with no answer is
  // read by its words.
  if (e instanceof ApiError && e.status !== 0) return e.status === 404;
  if (e instanceof DraftGoneError) return true;
  const msg = String((e as Error | null)?.message ?? e).toLowerCase();
  return (
    msg.includes("no such file") ||
    msg.includes("not found") ||
    msg.includes("os error 2") ||
    msg.includes("enoent")
  );
}

function missingFragment(content: string): string | null {
  const normalized = content
    .split(/\r?\n/)
    .map((line) => line.trim())
    .find((line) => line.length >= 8);
  if (!normalized) return null;
  return normalized.length > 80 ? normalized.slice(0, 80) : normalized;
}

/// How often each file tab was told its file is gone (`markFileMissing`), by tab id. A tab told so again, over the state it had or after its file came back, holds another missing state than the one something asked over before (`saveHereAsked`).
const missingMarks = new Map<string, number>();

/// How often each file tab began to miss its file, by tab id: a mark (`markFileMissing`) of a tab that had its file begins a spell, a mark of a tab still missing it goes on with the spell it is in, and the tab having its file again ends the spell.
const missingSpells = new Map<string, number>();

/// The spell of tab `tabId`'s missing its file (`missingSpells`). A reader that kept the spell its own mark was in, and finds the tab still missing its file in that spell, knows the tab has not had its file since, however often it was told again that the file is gone.
export function missingSpellOf(tabId: string): number {
  return missingSpells.get(tabId) ?? 0;
}

function markFileMissing(t: FileTab): void {
  t.error = null;
  t.loading = false;
  missingMarks.set(t.id, (missingMarks.get(t.id) ?? 0) + 1);
  if (t.fileMissing === null) missingSpells.set(t.id, (missingSpells.get(t.id) ?? 0) + 1);
  t.fileMissing = {
    path: t.path,
    // A pumped tab's text is its hub's alone: its saved text is its load's, which the file may have left long since.
    fragment: missingFragment(pumpedLoad(t) ? t.content : t.content || t.saved),
  };
  // An external-edit prompt has nothing left to ask of a file that is gone, and its Reload would empty the tab.
  if (conflictDialog.open && conflictDialog.tabId === t.id) {
    dismissConflict();
  }
}

/// Set of paths with unsaved changes across all panes. Used by the
/// file tree to surface the same dirty indicator the per-tab UI shows.
export function dirtyPaths(): Set<string> {
  const out = new Set<string>();
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "file" && isDirty(t)) out.add(t.path);
    }
  }
  return out;
}

// ---- serialization for URL-based persistence -----------------------------

// Tree-shaped serialized form. We store the layout as a recursive
// shape without IDs; restore generates fresh IDs. Tabs carry just
// enough to reconstruct each variant.
//   k: compact tab-kind discriminator. Legacy "s" settings and "h" health
//      entries are dropped on restore; current kinds are reconstructed below.
//   p,m,o only meaningful for files
//   a: active tab in this pane (one per pane)
//   f: focused pane (one per layout)
export type SerTab = {
  k?: "f" | "b" | "s" | "g" | "h" | "t" | "d" | "x" | "v";
  p?: string;
  /// The lifetime id of the draft `p` is a path of. Present for a draft's
  /// file alone, whose `p` is then the server's draft path.
  di?: string;
  n?: string;
  m?: Mode;
  a?: 1;
  o?: 1;
  /// Outline pane (left-side) visibility. Default off, so we only
  /// emit `ol: 1` when the user has opted the outline in.
  ol?: 1;
  /// Slides preview open flag. Omitted when closed.
  spo?: 1;
  /// Slides preview slide index. Emitted when preview is open or
  /// the stored index is non-zero.
  sp?: number;
  /// Slides preview mode. Omitted for regular preview.
  spm?: "p";
  /// Style toolbar visibility the user chose: `1` shown, `0` hidden.
  /// Omitted until they choose, so a restore lands on the restoring
  /// device's default.
  s?: 0 | 1;
  /// User-toggled read mode. Default is write; we only emit
  /// `r: 1` when the user explicitly flipped a tab into read
  /// mode so the common case keeps the hash short. fsWritable
  /// is NOT persisted (it's a disk property; refreshed on first
  /// loadTabContent).
  r?: 1;
  /// Persisted caret as `[from, to]`. Omitted when at offset 0 so
  /// fresh tabs keep the hash short. The active editor mirrors
  /// `tab.caret` here on every selection change.
  c?: [number, number];
  /// Syntax-highlight toggle. Default is "on" so we only emit
  /// `h: 0` when the user has explicitly disabled highlighting
  /// for this tab. Restores without the field land on default-on.
  h?: 0;
  /// Terminal PTY session id. Only emitted in the per-window
  /// session payload, never in the shareable URL hash.
  tsid?: string;
  /// Terminal was created through the HTTP control channel; restart
  /// uses the server-side restart endpoint.
  tc?: 1;
  /// Terminal broadcast group. Emitted only when non-default so a
  /// reattach after reload keeps the terminal in its group (and the
  /// SPA group stays consistent with the server's per-session tab_group).
  tg?: string;
  /// Shell profile id the terminal was opened with. Emitted only when set, so
  /// a tab on the default profile keeps the hash short. Deliberately its own
  /// key rather than riding `spawnCommand`, which is one-shot and never
  /// serialized: a reload must reopen the tab on the shell the user picked.
  tp?: string;
  /// Negotiated keyboard-protocol snapshot (modifyOtherKeys / kitty
  /// flags). Emitted only for a live session with non-default state so
  /// Shift+Enter -> newline survives a reload reattaching to a long-lived
  /// agent. See `TerminalTab.keyboardProtocol`.
  kp?: SerializedKeyboardProtocolState;
  /// Valid only beside kp and the session id that owns it.
  kpg?: number;
  /// Rich Prompt per-terminal draft path (<draftsDir>/<name>/draft.md). Persisted
  /// so a reload rebinds the per-terminal Rich Prompt draft + the close
  /// cleanup deletes the right draft folder. Per-window session payloads only.
  rpd?: string;
  /// The lifetime id of the draft `rpd` is a path of, as `di` is for `p`.
  rpi?: string;
  /// Rich Prompt composer caret as `[from, to]`. Omitted at offset 0 (the
  /// fresh-composer default). Per-window session payloads only, like `rpd`
  /// (the caret indexes into the draft the same payload carries).
  rpc?: [number, number];
  /// Rich Prompt bubble drag-resized height in px. Omitted at the default
  /// auto height. Per-window session payloads only.
  rph?: number;
  /// Rich Prompt in-flight message (id + phase) so a queued message survives a
  /// window reload (GAP 2 / the reload contract): on reattach it is re-proved
  /// against the `session` frame's `queued_prompt_ids` (still queued → re-lock +
  /// re-show with position; drained → clear). Only the actionable in-flight
  /// phases ("sent"/"queued") are persisted. Per-window session payloads only.
  pp?: { id: string; ph: "sent" | "queued" };
  /// Rich Prompt bubble was visible -- reshow it on reload so a restored queued
  /// message is actionable without re-toggling Cmd+Shift+P. Session payloads only.
  rpv?: 1;
  /// Rich Prompt bubble's style toolbar was shown -- a reload shows it again,
  /// as a file tab's `s` keeps its toolbar. Session payloads only.
  rpt?: 1;
  /// Team Work spawn-agents dialog config draft for a pending LEAD terminal, so
  /// a reload reopens the dialog with exactly what the user was editing. Stored
  /// verbatim (the session blob isn't size-constrained like the URL hash).
  /// Per-window session payloads ONLY -- kept out of the shareable URL hash since
  /// a member's `env` can carry secrets. See `TerminalTab.teamWorkPending`.
  twk?: TeamDialogConfig;
  /// Graph tab state. `gm` and `gs` are read, never written: the mode and
  /// the scope id a tab carried when a graph could be the filesystem's or
  /// a language's, or scoped to a node.
  gm?: "s" | "f" | "l";
  gs?: string;
  gd?: number;
  gi?: 1;
  gf?: string;
  /// Expanded directory paths for the filesystem spine (graph expand /
  /// collapse). Workspace-relative; the root ("") is always expanded and
  /// omitted. Absent when nothing beyond the root is open.
  ge?: string[];
  gp?: string;
  /// Persisted live selection: `gn` is the last-tapped graph node id,
  /// `gnl` is the cached human-readable label so the tab title renders
  /// before graph data finishes reloading.
  gn?: string;
  gnl?: string;
  /// Browser tab state.
  bi?: 1;
  /// Per-tab File Browser view state. Selection (`bs`), workspace-info-
  /// showing flag (`bd`), expanded directory paths (`be`), and scroll
  /// offset (`bsc`). All optional; absence means default state.
  bs?: string;
  bp?: string;
  bo?: "name" | "kind" | "size" | "modified";
  br?: 1;
  bsel?: string[];
  bd?: 1;
  be?: string[];
  bsc?: number;
  /// Per-tab inspector / outline widths. `iw` covers every inspector;
  /// `ow` is FileTab only (outline pane). Emitted
  /// only when set so single-tab hashes stay clean.
  iw?: number;
  ow?: number;
  /// DashboardTab carousel slide cursor. 0 (the About slide, the
  /// default) is omitted to keep the hash compact.
  cs?: number;
  /// Selected indexing directory. Empty string is the workspace root.
  dsi?: string;
  /// Directories opened on the Search slide. The root is always open and
  /// omitted. Absent when nothing below it is open.
  de?: string[];
  dc?: string[];
  /// DashboardTab disabled slot indices. Omitted when empty (all slots
  /// enabled, the default).
  ds?: number[];
  /// DashboardTab auto-rotate flag. Omitted when true (the default);
  /// emitted as false when the tab opted out of auto-rotation.
  ar?: boolean;
  /// Stable extension id. The authenticated entry URL is intentionally never
  /// serialized; it is resolved from the process-local catalog after restore.
  xi?: string;
  /// VNC tab target and view options. Credentials are never serialized.
  vh?: string;
  vp?: number;
  vu?: string;
  vs?: "a";
  vo?: 1;
  vk?: 0;
};
export type SerFocusColor = "b" | "o" | "g" | "p" | "y";
export type SerHybridTheme = "d" | "l";
export type SerLeaf = {
  k: "l";
  t: SerTab[];
  f?: 1;
  wc?: SerFocusColor;
  pc?: SerFocusColor;
  /// Per-pane Hybrid side state.
  /// `t`: side A tabs.
  /// `bt`: side B tabs.
  /// `ht`: per-Hybrid theme override.
  /// `sb`: `1` when side B is visible.
  /// `bm` / `hb`: legacy config-back hints, ignored on restore.
  ht?: SerHybridTheme;
  sb?: 1;
  bm?: 1;
  bt?: SerTab[];
  hb?: SerHybridTheme;
};
export type SerSplit = {
  k: "s";
  d: "r" | "c";
  a: SerNode;
  b: SerNode;
  r?: number;
  wc?: SerFocusColor;
};
export type SerNode = SerLeaf | SerSplit;

type PaneModeConflictFieldPartition = {
  readonly included: readonly string[];
  readonly excluded: readonly string[];
};

/// Closed declaration of the serialized fields that do and do not belong to
/// Hybrid Nav's conflict domain. The comparator validates runtime keys against
/// these partitions before reading the included fields, so an unclassified
/// future field fails closed instead of silently acquiring semantics.
export const paneModeConflictFieldSets = {
  node: {
    included: ["k", "d", "r", "a", "b", "t", "bt", "sb", "f"],
    excluded: ["wc", "pc", "ht", "bm", "hb"],
  },
  tabs: {
    f: {
      // `di` is identity with `p`: one draft path under two lifetime ids
      // names two files.
      included: ["k", "a", "p", "di"],
      excluded: ["m", "o", "ol", "spo", "sp", "spm", "s", "r", "c", "h", "iw", "ow"],
    },
    t: {
      included: ["k", "a", "n", "tg", "tsid"],
      // `tp` is excluded for the same reason as `tc`: it is spawn provenance,
      // not identity. Which shell a tab was opened with does not make two
      // layouts semantically different -- `tsid` already identifies the live
      // PTY, and a session's shell cannot change without a restart.
      excluded: ["tc", "tp", "kp", "kpg", "rpd", "rpi", "rpc", "rph", "pp", "rpv", "rpt", "twk", "o", "iw"],
    },
    s: { included: ["k", "a"], excluded: [] },
    h: { included: ["k", "a"], excluded: [] },
    g: {
      included: ["k", "a"],
      excluded: ["gm", "gs", "gd", "gi", "gf", "ge", "gp", "gn", "gnl", "iw"],
    },
    b: {
      included: ["k", "a"],
      excluded: ["bi", "bs", "bd", "be", "bsc", "iw", "bp", "bo", "br", "bsel"],
    },
    d: { included: ["k", "a"], excluded: ["cs", "ds", "ar", "dsi", "de", "dc", "iw"] },
    x: { included: ["k", "a", "xi"], excluded: ["n"] },
    v: { included: ["k", "a", "vh", "vp", "vu"], excluded: ["vs", "vo", "vk", "n"] },
  },
} as const;

function paneModeFieldsAreClassified(
  value: object,
  partition: PaneModeConflictFieldPartition,
): boolean {
  const declared = new Set([...partition.included, ...partition.excluded]);
  return Object.keys(value).every((field) => declared.has(field));
}

function paneModeTabKind(tab: SerTab): NonNullable<SerTab["k"]> {
  return tab.k ?? "f";
}

function paneModeIncludedTabFieldEqual(
  field: string,
  kind: NonNullable<SerTab["k"]>,
  baseline: SerTab,
  incoming: SerTab,
): boolean {
  if (field === "k") return paneModeTabKind(baseline) === paneModeTabKind(incoming);
  if (field === "a") return (baseline.a === 1) === (incoming.a === 1);
  if (field === "p") return (baseline.p ?? "") === (incoming.p ?? "");
  if (field === "di") return (baseline.di ?? "") === (incoming.di ?? "");
  if (field === "xi") {
    return (baseline.xi?.trim() ?? "") === (incoming.xi?.trim() ?? "");
  }
  if (field === "vh") {
    return (baseline.vh?.trim() ?? "") === (incoming.vh?.trim() ?? "");
  }
  if (field === "vp") {
    return (baseline.vp ?? 5900) === (incoming.vp ?? 5900);
  }
  if (field === "vu") {
    return (baseline.vu?.trim() ?? "") === (incoming.vu?.trim() ?? "");
  }
  if (field === "n" && kind === "t") {
    return (
      (baseline.n?.trim() || "Terminal") ===
      (incoming.n?.trim() || "Terminal")
    );
  }
  if (field === "tg" && kind === "t") {
    return (
      (baseline.tg?.trim() || DEFAULT_TERMINAL_GROUP) ===
      (incoming.tg?.trim() || DEFAULT_TERMINAL_GROUP)
    );
  }
  if (field === "tsid" && kind === "t") {
    // A just-attached terminal gains its settled id without becoming a new
    // inventory item. Once both sides have ids, identity changes are real.
    return !baseline.tsid || !incoming.tsid || baseline.tsid === incoming.tsid;
  }
  return false;
}

function paneModeTabsSemanticallyEqual(
  baseline: readonly SerTab[],
  incoming: readonly SerTab[],
): boolean {
  if (baseline.length !== incoming.length) return false;
  return baseline.every((left, index) => {
    const right = incoming[index]!;
    const kind = paneModeTabKind(left);
    if (kind !== paneModeTabKind(right)) return false;
    const partition = paneModeConflictFieldSets.tabs[kind];
    if (
      !paneModeFieldsAreClassified(left, partition) ||
      !paneModeFieldsAreClassified(right, partition)
    ) {
      return false;
    }
    return partition.included.every((field) =>
      paneModeIncludedTabFieldEqual(field, kind, left, right),
    );
  });
}

function paneModeNodesSemanticallyEqual(
  baseline: SerNode,
  incoming: SerNode,
): boolean {
  const partition = paneModeConflictFieldSets.node;
  if (
    !paneModeFieldsAreClassified(baseline, partition) ||
    !paneModeFieldsAreClassified(incoming, partition) ||
    baseline.k !== incoming.k
  ) {
    return false;
  }
  return partition.included.every((field) => {
    if (field === "k") return true;
    if (field === "d") {
      return baseline.k !== "s" || baseline.d === (incoming as SerSplit).d;
    }
    if (field === "r") {
      return (
        baseline.k !== "s" ||
        (baseline.r ?? 0.5) === ((incoming as SerSplit).r ?? 0.5)
      );
    }
    if (field === "a") {
      return (
        baseline.k !== "s" ||
        paneModeNodesSemanticallyEqual(baseline.a, (incoming as SerSplit).a)
      );
    }
    if (field === "b") {
      return (
        baseline.k !== "s" ||
        paneModeNodesSemanticallyEqual(baseline.b, (incoming as SerSplit).b)
      );
    }
    if (field === "t") {
      return (
        baseline.k !== "l" ||
        paneModeTabsSemanticallyEqual(baseline.t, (incoming as SerLeaf).t)
      );
    }
    if (field === "bt") {
      return (
        baseline.k !== "l" ||
        paneModeTabsSemanticallyEqual(
          baseline.bt ?? [],
          (incoming as SerLeaf).bt ?? [],
        )
      );
    }
    if (field === "sb") {
      return (
        baseline.k !== "l" ||
        (baseline.sb === 1) === ((incoming as SerLeaf).sb === 1)
      );
    }
    if (field === "f") {
      return (
        baseline.k !== "l" ||
        (baseline.f === 1) === ((incoming as SerLeaf).f === 1)
      );
    }
    return false;
  });
}

export function paneModeLayoutsSemanticallyEqual(
  baseline: SerNode | null,
  incoming: SerNode | null,
): boolean {
  if (!baseline || !incoming) return baseline === incoming;
  return paneModeNodesSemanticallyEqual(baseline, incoming);
}

function clonePaneModeRemoteLayout(layout: SerNode | null): SerNode | null {
  return layout ? (JSON.parse(JSON.stringify(layout)) as SerNode) : null;
}

function markPaneModeStale(): void {
  paneMode.stale = true;
}

/// Screen an authoritative remote layout against the fixed entry snapshot.
/// Once stale, every subsequent snapshot replaces the pending value, including
/// a snapshot that happens to resemble the original baseline.
///
/// A tmux window's transaction never replaces the live tree, so nothing a
/// remote writes there conflicts with it: tmux's layout, and a peer's copy of
/// it, apply at once.
export function paneModeDeferRemoteLayout(incoming: SerNode | null): boolean {
  if (!paneMode.active || paneMode.tmux) return false;
  if (paneMode.stale) {
    paneMode.pendingRemoteLayout = clonePaneModeRemoteLayout(incoming);
    return true;
  }
  if (paneModeLayoutsSemanticallyEqual(paneMode.entryLayout, incoming)) {
    return false;
  }
  markPaneModeStale();
  paneMode.pendingRemoteLayout = clonePaneModeRemoteLayout(incoming);
  return true;
}

/// Authoritative terminal metadata callers invoke this only after detecting
/// and applying a settled live-pair change to `tab`. It never manufactures a
/// pending session snapshot. A tmux window's commit keeps the live tabs, and
/// with them the change. A tab the live tree does not hold, such as a staged
/// terminal settling its name, is the draft's alone, and the commit adopts
/// it with the change.
export function paneModeMarkStaleForAuthoritativeMetadata(tab: TerminalTab): void {
  if (!paneMode.active || paneMode.tmux) return;
  if (!allTerminalTabs().some((live) => live.id === tab.id)) return;
  markPaneModeStale();
}

function serializeFocusColor(color: FocusColor | undefined): { wc?: SerFocusColor } {
  if (color === "blue") return { wc: "b" };
  if (color === "orange") return { wc: "o" };
  if (color === "green") return { wc: "g" };
  if (color === "pink") return { wc: "p" };
  if (color === "grey") return { wc: "y" };
  return {};
}

function restoreFocusColor(color: SerFocusColor | undefined): FocusColor {
  if (color === "o") return "orange";
  if (color === "g") return "green";
  if (color === "p") return "pink";
  if (color === "y") return "grey";
  return "blue";
}

/// Expanded directory paths for a graph tab, excluding the always-open
/// root. Used to serialize the filesystem-spine expand/collapse state.
function graphExpandedList(expanded: Record<string, boolean>): string[] {
  return Object.keys(expanded).filter((k) => k && expanded[k]);
}

/// Rebuild a graph tab's expanded set from its serialized path list. The
/// root ("") is always expanded.
function graphExpandedFromList(
  list: string[] | undefined,
): Record<string, boolean> {
  const map: Record<string, boolean> = { "": true };
  if (Array.isArray(list)) {
    for (const p of list) if (typeof p === "string" && p) map[p] = true;
  }
  return map;
}

function encodeGraphTabFilters(f: GraphFilters): string {
  // The leading `2` is a version sentinel so the decoder can tell a
  // legacy payload (no prefix; missing `d`/`s` default ON) from a
  // current payload (prefix present; missing `d`/`s` mean explicit OFF).
  return [
    "2",
    f.link ? "l" : "",
    f.tag ? "t" : "",
    f.mention ? "m" : "",
    f.language ? "a" : "",
    f.img ? "i" : "",
    f.folder ? "f" : "",
    f.markdown ? "d" : "",
    f.source ? "s" : "",
  ].join("");
}

function decodeGraphTabFilters(s: string | undefined): GraphFilters {
  const src = s ?? "2ltmaifds";
  // A leading `2` marks the current payload format. Without it the
  // payload is from an older session and `markdown` / `source` default
  // ON; with it, missing chars are explicit OFF.
  const isV2 = src.startsWith("2");
  return {
    link: src.includes("l"),
    tag: src.includes("t"),
    mention: src.includes("m"),
    language: src.includes("a"),
    img: src.includes("i"),
    folder: src.includes("f"),
    markdown: isV2 ? src.includes("d") : true,
    source: isV2 ? src.includes("s") : true,
  };
}

/// "Copy link to graph": the launcher serializes a graph tab to a
/// `chan://graph?...` URL that reproduces the view when opened from a
/// markdown file. A custom-scheme URL survives a paste into markdown
/// intact and is trivial to detect on a link click. Round-trips
/// scope / depth / mode / filters / selection via `parseGraphLink`.
export const GRAPH_LINK_PREFIX = "chan://graph?";

export function graphLinkFor(tab: GraphTab): string {
  const params = new URLSearchParams();
  // `s` and `m` are the scope and mode a link named when a graph could be
  // scoped. A link without `s` is refused, here and by the release before
  // this one, so both are still written, as the only values left.
  params.set("s", "workspace");
  if (tab.depth !== 1) params.set("d", String(tab.depth));
  params.set("m", "s");
  params.set("f", encodeGraphTabFilters(tab.filters));
  if (tab.selectedNodeId != null) params.set("n", tab.selectedNodeId);
  // One `e` per opened directory: a directory's depth is the tree's
  // state, so a link without it would open on a closed tree.
  for (const dir of graphExpandedList(tab.expanded)) params.append("e", dir);
  return `${GRAPH_LINK_PREFIX}${params.toString()}`;
}

export type ParsedGraphLink = {
  depth: number;
  filters: GraphFilters;
  selectedNodeId: string | null;
  expanded: Record<string, boolean>;
};

/// Parse a `chan://graph?...` link back into the fields needed to open a
/// graph tab. Returns null when the string is not a graph link or carries
/// no `s`, which every link is written with. Lenient on the rest: missing
/// depth -> 1, missing filters -> all-on (decodeGraphTabFilters default).
/// A link whose `s` names a scope of its own reads as the workspace with
/// that scope's node selected.
export function parseGraphLink(link: string): ParsedGraphLink | null {
  const trimmed = link.trim();
  if (!trimmed.startsWith(GRAPH_LINK_PREFIX)) return null;
  let params: URLSearchParams;
  try {
    params = new URLSearchParams(trimmed.slice(GRAPH_LINK_PREFIX.length));
  } catch {
    return null;
  }
  const scopeId = params.get("s");
  if (!scopeId) return null;
  const depthRaw = params.get("d");
  const depth = depthRaw ? Number.parseInt(depthRaw, 10) : 1;
  const one = oneGraphOf(
    scopeId,
    params.get("n"),
    graphExpandedFromList(params.getAll("e")),
  );
  return {
    depth: Number.isFinite(depth) && depth > 0 ? depth : 1,
    filters: decodeGraphTabFilters(params.get("f") ?? undefined),
    selectedNodeId: one.select,
    expanded: one.expanded,
  };
}

/// A file tab's path as a layout saves it: a draft's as the server's path
/// with its lifetime id beside it, never the marked client string.
function serPathOf(path: string): Pick<SerTab, "p" | "di"> {
  const saved = persistedPath(path);
  return saved.d ? { p: saved.p, di: saved.d } : { p: saved.p };
}

/// The client path a saved file tab restores to. Empty for an entry that is
/// refused: a marked string where a saved layout holds a path.
function pathOfSer(sertab: SerTab): string {
  return revivedPath({ p: sertab.p ?? "", d: sertab.di }) ?? "";
}

function serPromptDraftOf(path: string): Pick<SerTab, "rpd" | "rpi"> {
  const saved = persistedPath(path);
  return saved.d ? { rpd: saved.p, rpi: saved.d } : { rpd: saved.p };
}

function promptDraftOfSer(
  ser: Pick<SerTab, "rpd" | "rpi"> | undefined,
): string | undefined {
  if (!ser?.rpd) return undefined;
  return revivedPath({ p: ser.rpd, d: ser.rpi }) ?? undefined;
}

/// Walk the layout starting at `nodeId`, producing a serializable tree.
function serializeTab(
  t: Tab,
  isActive: boolean,
  opts: SerializeLayoutOptions,
): SerTab {
  const active = isActive ? { a: 1 as const } : {};
  if (t.kind === "terminal") {
    return {
      k: "t",
      n: terminalTabName(t),
      ...(t.inspectorOpen ? { o: 1 as const } : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      ...(terminalTabGroup(t) !== DEFAULT_TERMINAL_GROUP
        ? { tg: terminalTabGroup(t) }
        : {}),
      ...(t.profile ? { tp: t.profile } : {}),
      ...(opts.terminalSessions && t.terminalSessionId
        ? {
            tsid: t.terminalSessionId,
            ...(t.controlledTerminal ? { tc: 1 as const } : {}),
            ...(() => {
              const kp = serializeKeyboardProtocolState(t.keyboardProtocol);
              const kpg = t.keyboardProtocolGeneration;
              return kp ? {
                kp,
                ...(isTerminalKeyboardProtocolGeneration(kpg) ? { kpg } : {}),
              } : {};
            })(),
          }
        : {}),
      ...(opts.terminalSessions && t.richPromptDraftPath
        ? serPromptDraftOf(t.richPromptDraftPath)
        : {}),
      // Rich Prompt composer caret + drag-resized height. The caret is
      // skipped at offset 0 (the fresh-composer default) so terminal
      // payloads stay compact, mirroring the file-tab `c` field.
      ...(opts.terminalSessions &&
      t.richPromptCaret &&
      (t.richPromptCaret.from !== 0 || t.richPromptCaret.to !== 0)
        ? {
            rpc: [t.richPromptCaret.from, t.richPromptCaret.to] as [
              number,
              number,
            ],
          }
        : {}),
      ...(opts.terminalSessions && t.richPromptHeight && t.richPromptHeight > 0
        ? { rph: Math.round(t.richPromptHeight) }
        : {}),
      // Persist a QUEUED Rich Prompt message (id + phase) + bubble visibility
      // so it survives a reload (GAP 2). Only "queued" (acked + in the queue)
      // is persisted: "sent" is a sub-300ms pre-ack transient, and terminal
      // phases resolve before any save. On reattach it's re-proved against the
      // session frame's queued_prompt_ids (kept+positioned, or cleared).
      ...(opts.terminalSessions && t.pendingPrompt?.phase === "queued"
        ? { pp: { id: t.pendingPrompt.id, ph: "queued" as const } }
        : {}),
      ...(opts.terminalSessions && isRichPromptVisible(t.id) ? { rpv: 1 as const } : {}),
      ...(opts.terminalSessions && isRichPromptToolbarOpen(t.id) ? { rpt: 1 as const } : {}),
      // Pending Team Work dialog config: session payloads only (never the
      // shareable URL hash). Reopens the dialog with the user's in-progress
      // config on reload.
      ...(opts.terminalSessions && t.teamWorkPending ? { twk: t.teamWorkPending } : {}),
      ...active,
    };
  }
  if (t.kind === "graph") {
    return {
      k: "g",
      ...(t.depth !== 1 ? { gd: t.depth } : {}),
      ...(t.inspectorOpen ? { gi: 1 as const } : {}),
      gf: encodeGraphTabFilters(t.filters),
      ...(graphExpandedList(t.expanded).length
        ? { ge: graphExpandedList(t.expanded) }
        : {}),
      // The workspace's own node has the id "", so both are written
      // whenever they are set, not whenever they are truthy.
      ...(t.pendingSelectId != null ? { gp: t.pendingSelectId } : {}),
      // Persist the live selection so reload restores both the selected
      // node and the selection-driven tab title before data reloads.
      ...(t.selectedNodeId != null ? { gn: t.selectedNodeId } : {}),
      ...(t.selectedNodeLabel ? { gnl: t.selectedNodeLabel } : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      ...active,
    };
  }
  if (t.kind === "browser") {
    const expanded = t.expanded?.filter((p) => p.length > 0) ?? [];
    return {
      k: "b",
      ...(t.inspectorOpen ? { bi: 1 as const } : {}),
      ...(t.selected ? { bs: t.selected } : {}),
      ...(t.directory !== undefined ? { bp: t.directory } : {}),
      ...(t.browserSort ? { bo: t.browserSort } : {}),
      ...(t.browserDescending ? { br: 1 as const } : {}),
      ...(t.selectedPaths?.length ? { bsel: [...t.selectedPaths] } : {}),
      ...(t.showWorkspace ? { bd: 1 as const } : {}),
      ...(expanded.length > 0 ? { be: expanded } : {}),
      ...(t.scroll && t.scroll > 0 ? { bsc: Math.round(t.scroll) } : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      ...active,
    };
  }
  if (t.kind === "dashboard") {
    return {
      k: "d",
      ...(typeof t.indexingSelectedId === "string" ? { dsi: t.indexingSelectedId } : {}),
      ...(t.indexingCollapsed?.length ? { dc: [...t.indexingCollapsed] } : {}),
      ...(t.indexingExpanded && t.indexingExpanded.length > 0
        ? { de: [...t.indexingExpanded] }
        : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      // Persist the carousel slide so reload restores the user to the
      // slide they were on. Skip at default (0) to keep the hash short.
      ...(typeof t.carouselSlide === "number" && t.carouselSlide > 0
        ? { cs: t.carouselSlide }
        : {}),
      // Persist the disabled slot set; omit when empty (all-on default).
      ...(t.disabledSlots && t.disabledSlots.length > 0
        ? { ds: t.disabledSlots }
        : {}),
      // Persist the auto-rotate opt-out; omit when on (the default).
      ...(t.autoRotate === false ? { ar: false } : {}),
      ...active,
    };
  }
  if (t.kind === "extension") {
    return {
      k: "x",
      xi: t.extensionId,
      n: t.title,
      ...active,
    };
  }
  if (t.kind === "vnc") {
    const defaultTitle = vncTabShortLabel(t.target);
    return {
      k: "v",
      ...(t.target.kind === "tcp"
        ? {
            vh: t.target.host,
            ...(t.target.port !== DEFAULT_VNC_PORT ? { vp: t.target.port } : {}),
          }
        : { vu: t.target.path }),
      ...(t.title !== defaultTitle ? { n: t.title } : {}),
      ...(t.scaleMode === "actual" ? { vs: "a" as const } : {}),
      ...(t.viewOnly ? { vo: 1 as const } : {}),
      ...(t.keyBarOpen ? {} : { vk: 0 as const }),
      ...active,
    };
  }
  // Only file tabs left; omit `k:"f"` since `"f"` is the default.
  // Skip the caret field when it sits at the doc start. New tabs
  // (and never-focused restored tabs) have caret==undefined; only
  // emit it when the user has moved off offset 0.
  const c =
    t.caret && (t.caret.from !== 0 || t.caret.to !== 0)
      ? { c: [t.caret.from, t.caret.to] as [number, number] }
      : {};
  const slidePreview = t.slidePreview;
  return {
    ...serPathOf(t.path),
    m: t.mode,
    ...active,
    ...(t.inspectorOpen ? { o: 1 as const } : {}),
    ...(t.outlineOpen ? { ol: 1 as const } : {}),
    ...(slidePreview?.open ? { spo: 1 as const } : {}),
    ...(slidePreview && (slidePreview.open || slidePreview.index > 0)
      ? { sp: clampSlidePreviewIndex(slidePreview.index) }
      : {}),
    ...(slidePreview?.open && slidePreview.mode === "play"
      ? { spm: "p" as const }
      : {}),
    ...(t.styleToolbarOpen === null ? {} : { s: t.styleToolbarOpen ? (1 as const) : (0 as const) }),
    ...(t.readMode ? { r: 1 as const } : {}),
    ...(t.syntaxHighlight ? {} : { h: 0 as const }),
    ...(t.inspectorWidth && t.inspectorWidth > 0
      ? { iw: Math.round(t.inspectorWidth) }
      : {}),
    ...(t.outlineWidth && t.outlineWidth > 0
      ? { ow: Math.round(t.outlineWidth) }
      : {}),
    ...c,
  };
}

function serializeHybridTheme(
  theme: HybridTheme | undefined,
): SerHybridTheme | undefined {
  if (theme === "dark") return "d";
  if (theme === "light") return "l";
  return undefined;
}

function serializeNode(
  nodeId: string,
  opts: SerializeLayoutOptions,
): SerNode | null {
  const n = layout.nodes[nodeId];
  if (!n) return null;
  if (n.kind === "leaf") {
    const serializeSide = (tabs: Tab[], activeId: string | null): SerTab[] =>
      tabs.map((t) => {
        if (t.kind === "terminal") {
          opts.cliReloadBits?.push(t.cliReloadNotice ? 2 : t.cliCommandPending ? 1 : 0);
        }
        return serializeTab(t, t.id === activeId, opts);
      });
    const tabs = serializeSide(n.tabs, n.activeTabId);
    const bTabs = serializeSide(n.bTabs ?? [], n.bActiveTabId ?? null);
    const out: SerLeaf = {
      k: "l",
      t: tabs,
      ...(n.id === layout.activePaneId ? { f: 1 as const } : {}),
    };
    const ht = serializeHybridTheme(n.theme);
    if (ht) out.ht = ht;
    if (bTabs.length > 0) out.bt = bTabs;
    if (paneSide(n) === "b") out.sb = 1;
    return out;
  }
  const a = serializeNode(n.a, opts);
  const b = serializeNode(n.b, opts);
  if (!a || !b) return null;
  // Only emit `r` if the split has been resized off the 50/50
  // default. Tiny rounding kindness so the URL hash stays short.
  const rRound = Math.round(n.ratio * 1000) / 1000;
  const rField = Math.abs(rRound - 0.5) > 0.001 ? { r: rRound } : {};
  return { k: "s", d: n.direction === "row" ? "r" : "c", a, b, ...rField };
}

/// Snapshot of the layout for persistence in the URL hash. Returns
/// `null` for a single empty blue pane, so we
/// don't litter the URL when there's nothing to save.
type SerializeLayoutOptions = {
  terminalSessions?: boolean;
  cliReloadBits?: number[];
};

export function serializeLayout(opts: SerializeLayoutOptions = {}): SerNode | null {
  const tree = serializeNode(layout.rootId, opts);
  if (!tree) return null;
  const serialized = {
    ...tree,
    ...serializeFocusColor(layout.focusColor),
  };
  if (
    serialized.k === "l" &&
    serialized.t.length === 0 &&
    (serialized.bt?.length ?? 0) === 0 &&
    (!serialized.wc || serialized.wc === "b")
  )
    return null;
  return serialized;
}

// ---- per-kind constructors for serialized tabs ---------------------------
//
// One place maps a SerTab onto a fresh live tab object, shared by
// `restoreLayout` (bootstrap restore) and `reconcileLayout` (live co-view
// creates). Caller-specific concerns stay with the callers: positional
// session grafts for terminals arrive via `savedTerm`, and the rpv
// bubble-reshow side effect, active markers, and content loads are the
// caller's job.

function restoreGraphTabFromSer(sertab: SerTab): GraphTab {
  // Prefer `gn` (persisted live selection) as the post-restore
  // seed so the user lands on the same focal node. The graph
  // load consumes `pendingSelectId` once; `selectedNodeId`
  // stays so the tab title remains selection-driven.
  const selectedNodeId = typeof sertab.gn === "string" ? sertab.gn : null;
  const selectedNodeLabel = typeof sertab.gnl === "string" ? sertab.gnl : null;
  // A tab saved with a scope of its own, in any of the modes a graph had,
  // reads as the one graph with that scope's node selected.
  const one = oneGraphOf(
    sertab.gs || "workspace",
    sertab.gp ?? selectedNodeId,
    graphExpandedFromList(sertab.ge),
  );
  return {
    kind: "graph",
    id: id("graph"),
    title: GRAPH_TAB_TITLE,
    depth: Number.isFinite(sertab.gd) ? Math.max(0, Number(sertab.gd)) : 1,
    expanded: one.expanded,
    filters: decodeGraphTabFilters(sertab.gf),
    inspectorOpen: sertab.gi === 1,
    pendingSelectId: one.select,
    selectedNodeId,
    selectedNodeLabel,
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
  };
}

function restoreBrowserTabFromSer(sertab: SerTab): BrowserTab {
  return {
    kind: "browser",
    id: id("browser"),
    title: "Files",
    inspectorOpen: sertab.bi === 1,
    ...(typeof sertab.bs === "string" ? { selected: sertab.bs } : {}),
    ...(typeof sertab.bp === "string" ? { directory: sertab.bp } : {}),
    ...(["name", "kind", "size", "modified"].includes(sertab.bo ?? "") ? { browserSort: sertab.bo } : {}),
    ...(sertab.br === 1 ? { browserDescending: true } : {}),
    ...(Array.isArray(sertab.bsel) ? { selectedPaths: sertab.bsel.filter((p) => typeof p === "string") } : {}),
    ...(sertab.bd === 1 ? { showWorkspace: true } : {}),
    ...(Array.isArray(sertab.be) && sertab.be.length > 0
      ? { expanded: sertab.be.filter((p) => typeof p === "string") }
      : {}),
    ...(typeof sertab.bsc === "number" && sertab.bsc > 0
      ? { scroll: sertab.bsc }
      : {}),
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
  };
}

function restoreTerminalTabFromSer(
  sertab: SerTab,
  savedTerm?: SerTab,
): TerminalTab {
  const terminalSessionId = sertab.tsid ?? savedTerm?.tsid;
  const group = (sertab.tg ?? savedTerm?.tg)?.trim();
  const profile = (sertab.tp ?? savedTerm?.tp)?.trim();
  // Keep the snapshot and its provenance from the same serialized source.
  // A session answer validates them before replay; a legacy snapshot has
  // no generation and must not borrow one from the saved-session graft.
  const kpSource = sertab.kp != null ? sertab : savedTerm;
  const kpSnapshot = terminalSessionId && (!kpSource?.tsid || kpSource.tsid === terminalSessionId)
    ? kpSource?.kp
    : undefined;
  const kpg = kpSource?.kpg;
  // Restore an in-flight Rich Prompt message (GAP 2). It re-locks the
  // bubble on mount; the `session` frame's `queued_prompt_ids` then
  // re-proves it (still queued → keep + position; drained → clear) via
  // reproveRestoredPrompt.
  const pp = sertab.pp ?? savedTerm?.pp;
  // Restore a pending Team Work dialog config (#4 reload-survival). The
  // hash carries no `twk` (session-only), so a hash reload sources it
  // from the `savedTerm` graft, same as `tsid`. Presence makes
  // `findTeamWorkPendingLead` reopen the dialog post-restore.
  const twk = sertab.twk ?? savedTerm?.twk;
  // Rich Prompt composer caret + height (session-only, like `rpd`).
  const rpc = sertab.rpc ?? savedTerm?.rpc;
  const rph = sertab.rph ?? savedTerm?.rph;
  return {
    kind: "terminal",
    id: id("term"),
    title: sertab.n || "Terminal",
    createdAt: Date.now(),
    inspectorOpen: sertab.o === 1,
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
    broadcastEnabled: false,
    broadcastTargetIds: [],
    terminalSessionId,
    controlledTerminal: sertab.tc === 1 || savedTerm?.tc === 1,
    group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
    profile: profile || undefined,
    keyboardProtocol: kpSnapshot
      ? restoreKeyboardProtocolState(kpSnapshot)
      : undefined,
    keyboardProtocolGeneration: kpSnapshot && kpSource?.tsid === terminalSessionId &&
      isTerminalKeyboardProtocolGeneration(kpg) ? kpg : undefined,
    richPromptDraftPath: promptDraftOfSer(sertab) ?? promptDraftOfSer(savedTerm),
    ...(Array.isArray(rpc) && rpc.length === 2
      ? { richPromptCaret: { from: rpc[0], to: rpc[1] } }
      : {}),
    ...(typeof rph === "number" && rph > 0
      ? { richPromptHeight: rph }
      : {}),
    ...(pp && (pp.ph === "sent" || pp.ph === "queued")
      ? { pendingPrompt: { id: pp.id, phase: pp.ph } }
      : {}),
    ...(twk ? { teamWorkPending: twk } : {}),
  };
}

function restoreDashboardTabFromSer(sertab: SerTab): DashboardTab {
  // Sanitize the disabled-slot set to in-range indices; ignore
  // it entirely if it would leave no slot enabled (malformed
  // hash) so the carousel can never restore blank.
  const rawDs = Array.isArray(sertab.ds)
    ? [...new Set(sertab.ds)]
        .filter(
          (n) =>
            Number.isInteger(n) && n >= 0 && n < DASHBOARD_SLOT_COUNT,
        )
        .sort((a, b) => a - b)
    : [];
  const disabledSlots =
    rawDs.length > 0 && DASHBOARD_SLOT_ORDER.some((i) => dashboardSlotAvailable(i) && !rawDs.includes(i))
      ? rawDs
      : [];
  const validDirectory = (dir: unknown): dir is string =>
    typeof dir === "string" && dir.split("/").every((part) => part !== "" && part !== "..");
  const selected =
    typeof sertab.dsi === "string" && (sertab.dsi === "" || (
      sertab.dsi.startsWith("directory:") && validDirectory(sertab.dsi.slice("directory:".length))
    ))
      ? sertab.dsi
      : null;
  // The slide draws a directory only under opened ones. A saved tab can
  // name a nested selection with nothing opened above it, as a session
  // from a release whose slide drew the whole tree does: the directories
  // above the selection open with it, so Details has its node.
  // Keep saved path lists bounded even when restoring a shared link.
  const indexingExpanded: string[] = [];
  const seen = new Set<string>();
  const encoder = new TextEncoder();
  let queryBytes = 0;
  for (const dir of [
    ...(Array.isArray(sertab.de) ? sertab.de : []),
    ...(selected ? dirsAbove(selected.slice("directory:".length)) : []),
  ]) {
    if (!validDirectory(dir) || seen.has(dir) || encoder.encode(dir).byteLength > DASHBOARD_RESTORED_DIRECTORY_BYTES) continue;
    let encoded: string;
    try {
      encoded = encodeURIComponent(dir);
    } catch {
      continue;
    }
    const bytes = (indexingExpanded.length ? 1 : 0) + "open=".length + encoded.length;
    if (queryBytes + bytes > DASHBOARD_RESTORED_QUERY_BYTES) break;
    indexingExpanded.push(dir);
    seen.add(dir);
    queryBytes += bytes;
    if (indexingExpanded.length === DASHBOARD_MAX_RESTORED_DIRECTORIES) break;
  }
  const indexingCollapsed = Array.isArray(sertab.dc)
    ? [...new Set(sertab.dc.slice(0, DASHBOARD_MAX_RESTORED_DIRECTORIES)
      .filter((dir) => validDirectory(dir) && !seen.has(dir) && encoder.encode(dir).byteLength <= DASHBOARD_RESTORED_DIRECTORY_BYTES))]
    : [];
  const tab: DashboardTab = {
    kind: "dashboard",
    id: id("dashboard"),
    title: "Dashboard",
    ...(indexingCollapsed.length > 0 ? { indexingCollapsed } : {}),
    ...(selected !== null ? { indexingSelectedId: selected } : {}),
    ...(indexingExpanded.length > 0 ? { indexingExpanded } : {}),
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
    ...(disabledSlots.length > 0 ? { disabledSlots } : {}),
  };
  // Restore the carousel slide when the hash carries one, clamping
  // off a disabled slot to the first enabled one. Absence falls
  // back to the saved default Workspace (slot 0), if available.
  if (typeof sertab.cs === "number" && sertab.cs > 0) {
    const want = Math.max(0, Math.floor(sertab.cs));
    tab.carouselSlide = want < DASHBOARD_SLOT_COUNT && dashboardSlotEnabled(tab, want)
      ? want
      : firstEnabledSlot(tab);
  } else if (!dashboardSlotEnabled(tab, 0)) {
    tab.carouselSlide = firstEnabledSlot(tab);
  }
  if (sertab.ar === false) tab.autoRotate = false;
  return tab;
}

function restoreExtensionTabFromSer(sertab: SerTab): ExtensionTab | null {
  const extensionId = sertab.xi?.trim() ?? "";
  if (!/^[a-z0-9][a-z0-9_-]{0,63}$/.test(extensionId)) return null;
  return {
    kind: "extension",
    id: id("extension"),
    title: sertab.n?.trim() || extensionId,
    extensionId,
  };
}

function restoreVncTabFromSer(sertab: SerTab): VncTab | null {
  const raw =
    typeof sertab.vu === "string"
      ? { kind: "unix", path: sertab.vu }
      : typeof sertab.vh === "string"
        ? { kind: "tcp", host: sertab.vh, port: sertab.vp ?? DEFAULT_VNC_PORT }
        : null;
  const target = validateVncTarget(raw);
  if (!target) return null;
  return {
    kind: "vnc",
    id: id("vnc"),
    title: sertab.n?.trim() || vncTabShortLabel(target),
    target,
    scaleMode: sertab.vs === "a" ? "actual" : "fit",
    viewOnly: sertab.vo === 1,
    keyBarOpen: sertab.vk !== 0,
  };
}

/// Close a file tab that MOVED to another window.
///
/// A move is not a destroy, and the ordinary close path cannot tell the
/// difference. Run it on a draft and it offers promote / discard / cancel: the
/// discard deletes the very file the target window just opened, the promote
/// moves it out from under the target's path, and the cancel leaves the same
/// draft open in both windows. An empty or pristine-seed draft is not even
/// asked about - it is discarded outright.
///
/// So the move flushes the buffer (the target reads the file from disk) and
/// then closes with `force`, which is what skips the draft flow. This is the
/// file-tab counterpart of `markTerminalMovingOut`: the terminal path already
/// distinguishes a move from a kill, and this one did not. The close says
/// the file moved, so a draft leaves nothing here for a reopen to open
/// beside the window that holds it.
///
/// A tab a pump holds has no file write to flush by: it closes by `closePumpedTabAfterMove`.
///
/// A save that fails leaves the tab open HERE, accepting a tab visible in both
/// windows over destroying a buffer that never reached disk. So does a load
/// that reads over unsaved text: the tab holds that text until the load's
/// install, a save over a load writes nothing, and the target window reads
/// the file from disk, which lacks it.
///
/// `paneId` is the pane the tab was dragged from, the draft's while Hybrid
/// Nav is up, so the tab is the one the close below finds
/// (`tabNamedInPane`): a tab this function did not find would be closed
/// with nothing flushed or saved.
export async function closeFileTabAfterMove(
  paneId: string,
  tabId: string,
): Promise<void> {
  const tab = tabNamedInPane(paneId, tabId);
  if (!tab) return;
  if (tab.kind === "file" && pumpFor(tab.id) !== undefined && replicaReadingOf(tab) !== null) {
    await closePumpedTabAfterMove(paneId, tab);
    return;
  }
  if (tab.kind === "file") {
    notePersonWrite(tab.tabLifetimeId);
    if (closeRefusesWrite(tab)) return;
    sendTabEdits(tab.id);
  }
  if (tab.kind === "file" && tab.loading && holdsUnsavedText(tab)) {
    notify(`${namedSaveError(tab, "it is still loading from disk")} It stays in this window.`);
    return;
  }
  // A missing file's text, or a gone draft's, may be the tab's only copy, and
  // the target window reads the path, where no file is: the tab stays here.
  // So does one whose file a check has not answered for, which may be gone.
  if (tab.kind === "file" && (holdsMissingFileText(tab) || holdsGoneDraftText(tab))) {
    notify(`${tabLabel(tab)} may hold the only copy of its text, whose file is gone. It stays in this window.`);
    return;
  }
  if (tab.kind === "file" && holdsUncheckedFileText(tab)) {
    notify(`${tabLabel(tab)} may hold the only copy of its text: its file may be gone, and the check could not read it. It stays in this window.`);
    return;
  }
  if (tab.kind === "file" && isDirty(tab)) {
    try {
      await performSave(tab);
    } catch (e) {
      const live = tabOfLife(tab) ?? tab;
      sayClassicSaveFailure(live, e);
      notify(`${tabLabel(live)} was not saved and stays in this window.`);
      return;
    }
    // The close below is of the tab that moved. One that closed while its
    // save ran is gone already, and another opened under its id since is not
    // the tab the other window took: it stays.
    const live = tabOfLife(tab);
    if (live === null) return;
    // A load that began while the save waited holds the tab's text until its
    // install and reads as not dirty meanwhile: the tab stays, as it does
    // where the load was reading before the move.
    if (live.loading && holdsUnsavedText(live)) {
      notify(`${namedSaveError(live, "it is still loading from disk")} It stays in this window.`);
      return;
    }
    if (isDirty(live)) {
      if (live.saveError) notify(`${tabLabel(live)} was not saved and stays in this window.`);
      return;
    }
  }
  await closeTab(paneId, tabId, { force: true, file: "moved" });
}

/// `closeFileTabAfterMove` for a tab a pump holds. The other window's open reads the file, which says nothing of what this window has not had confirmed, and no save may write the text whole. So the input of every mounted body is held, never sent by the editor, and read into the hub; the pump is kicked and waited on until its work settles or the local drain's deadline from now passes, with no wait for the disk. The tab closes only where, read again at the end, it is the same tab of the same pane, life, load and path, no close holds it, and nothing of it is at risk: an unsettled or failed reading, input still unread in any body or any view of the hub (`tabInputAtRisk`), a load, or a missing or unchecked file keeps it here with the notice, save error or not.
async function closePumpedTabAfterMove(paneId: string, tab: FileTab): Promise<void> {
  const startedAt = Date.now();
  notePersonWrite(tab.tabLifetimeId);
  if (closeRefusesWrite(tab)) return;
  noteInputHold(tab.id, holdTabEdits(tab.id));
  const early = pumpedMoveStays(tab, false);
  if (early !== null) {
    notify(early);
    return;
  }
  const loads = tabLoadVersions.get(tab.id);
  const pump = pumpFor(tab.id);
  hubFor(tab.id)?.drainInput();
  pump?.kick();
  closeModules ??= await Promise.all([import("./closePreflight.svelte"), import("./closeState.svelte")]);
  const deadline = startedAt + closeModules[0].LOCAL_DRAIN_MS;
  if (pump !== undefined) await pump.whenSettled(deadline, new AbortController().signal);
  const live = tabOfLife(tab);
  if (live === null) return;
  const named = tabNamedInPane(paneId, live.id);
  if (named?.kind !== "file" || named.tabLifetimeId !== live.tabLifetimeId) return;
  if (closeRefusesWrite(live)) return;
  noteInputHold(live.id, holdTabEdits(live.id));
  const moved = tabLoadVersions.get(live.id) !== loads || live.path !== tab.path || pumpFor(live.id) !== pump;
  const stays = moved ? `${tabLabel(live)} was not saved and stays in this window.` : pumpedMoveStays(live, true);
  if (stays !== null) {
    notify(stays);
    return;
  }
  await closeTab(paneId, live.id, { force: true, file: "moved" });
}

/// The notice that keeps a pumped tab in this window after its move, or null where nothing of it is at risk. Before the wait (`settled` false) only what no wait can end counts; after it, every risk does.
function pumpedMoveStays(t: FileTab, settled: boolean): string | null {
  if (t.loading) return `${namedSaveError(t, "it is still loading from disk")} It stays in this window.`;
  if (holdsMissingFileText(t) || holdsGoneDraftText(t)) {
    return `${tabLabel(t)} may hold the only copy of its text, whose file is gone. It stays in this window.`;
  }
  if (holdsUncheckedFileText(t)) {
    return `${tabLabel(t)} may hold the only copy of its text: its file may be gone, and the check could not read it. It stays in this window.`;
  }
  if (!settled) return null;
  const risks = pumpedTabRisks(t);
  if (inputUncaptured(t.tabLifetimeId) || tabInputAtRisk(t.id) || risks === null || risks.length > 0) {
    return `${tabLabel(t)} was not saved and stays in this window.`;
  }
  return null;
}

/// The copy of a pumped tab's text out to another file, by the tab's lifetime: one at a time, and a close waits on it as on a save (`writesOut`). Reactive.
const replicaExports = new SvelteMap<string, Promise<void>>();

/// How a copy of a pumped tab's text to another file ended. `created`: the file holds the text the tab held when the copy was asked for; `current` says the tab still holds that text, of the same life, load and pump. `exists` (409) and `too-large` (413) wrote nothing; `uncertain` may have written the file; `failed` carries the reason. `refused` sent nothing: no pump holds the tab, a copy of it is already out, a close holds its writes, or its editor holds input it could not read.
///
/// `own-file`: the name resolves to the tab's own file. `changed`: nothing in the tab's reading offers a copy, or the tab's life, path, load, pump, text or count of the person's edits, or the ground that offered the copy, is not what it was at the offer made before its name was asked (`ReplicaCopyOffer`).
export type ReplicaExport =
  | { kind: "created"; current: boolean }
  | { kind: "exists" }
  | { kind: "too-large" }
  | { kind: "uncertain" }
  | { kind: "failed"; reason: string }
  | { kind: "refused"; why: "no-replica" | "busy" | "held" | "input" | "own-file" | "changed" };

type ReplicaCopyRefusal = Extract<ReplicaExport, { kind: "refused" }>;

/// What in a pumped tab's reading offers a copy of its text to another file, most pressing first: a stop, a file gone from the server, an edit the server could not record, a text larger than the server keeps live, a sync request the server refused, the last number given out with no fresh allocator to take over, or input held at the numbering limit. Empty where nothing holds the tab's edits back from its file. The tab's banner offers Save a copy for exactly these.
export function replicaCopyGrounds(r: NonNullable<ReturnType<typeof replicaReadingOf>>): string[] {
  const grounds: string[] = [];
  if (r.stop !== null) grounds.push(`stop:${r.stop}`);
  if (r.missing) grounds.push("missing");
  if (r.recordFailure !== null) grounds.push("record-failure");
  if (r.sizeBlocked === "over-budget") grounds.push("size");
  if (r.exchangeRefused !== null) grounds.push("refused");
  if (r.sizeBlocked === "no-allocator") grounds.push("no-allocator");
  if (r.numberingHeld) grounds.push("numbering");
  return grounds;
}

/// A copy of a pumped tab's text as offered, before its name is asked: the tab's life, path, load, hub and pump, the text it held then (its input read), the count of the person's edits of it then (`localEditRevision`), and the ground that offered the copy. The copy goes out only where all of them still stand once the name is given (`exportReplicaCopy`). The count is the person's edits, not the hub's revision, which every engine step moves, a retry of the push whose failure offered the copy among them: an edit taken back by an undo restores the text and still moves the count.
export interface ReplicaCopyOffer {
  readonly tabId: string;
  readonly lifetime: string;
  readonly path: string;
  readonly loads: number | undefined;
  readonly hub: NonNullable<ReturnType<typeof hubFor>>;
  readonly pump: NonNullable<ReturnType<typeof pumpFor>>;
  readonly text: string;
  readonly revision: number;
  readonly ground: string;
}

/// Takes the offer of a copy of `tabId`'s text, before its name is asked: refused where no pump holds the tab, a close holds its writes, its editor holds input it could not read, or nothing in its reading offers a copy (`changed`).
export function offerReplicaCopy(tabId: string): ReplicaCopyOffer | ReplicaCopyRefusal {
  const tab = liveFileTabById(tabId);
  const hub = hubFor(tabId);
  const pump = pumpFor(tabId);
  if (tab === null || hub === undefined || pump === undefined || replicaReadingOf(tab) === null) {
    return { kind: "refused", why: "no-replica" };
  }
  if (closeRefusesWrite(tab)) return { kind: "refused", why: "held" };
  hub.drainInput();
  if (tabInputAtRisk(tab.id)) return { kind: "refused", why: "input" };
  const reading = replicaReadingOf(tab);
  const ground = reading === null ? undefined : replicaCopyGrounds(reading)[0];
  if (ground === undefined) return { kind: "refused", why: "changed" };
  return {
    tabId, lifetime: tab.tabLifetimeId, path: tab.path, loads: tabLoadVersions.get(tabId), hub, pump, text: hub.text(),
    revision: localEditRevision(tab.tabLifetimeId), ground,
  };
}

/// A path as the workspace resolves it: a leading `/`, empty names and `.` names fall away, so `./notes/a.md`, `/notes/a.md` and `notes//a.md` all name `notes/a.md`. A `..` name stays, and the server refuses it.
function workspaceRelPath(path: string): string {
  return path.split("/").filter((name) => name !== "" && name !== ".").join("/");
}

/// Whether `offer` still stands for `tab` as it is now, its input read: the same life, path, load, hub, pump, text and count of the person's edits, and the ground that offered the copy still among its reading's.
function offerStands(offer: ReplicaCopyOffer, tab: FileTab, hub: ReplicaCopyOffer["hub"], pump: ReplicaCopyOffer["pump"], text: string): boolean {
  const reading = replicaReadingOf(tab);
  return offer.tabId === tab.id && offer.lifetime === tab.tabLifetimeId && offer.path === tab.path &&
    offer.loads === tabLoadVersions.get(tab.id) && offer.hub === hub && offer.pump === pump && offer.text === text &&
    offer.revision === localEditRevision(tab.tabLifetimeId) &&
    reading !== null && replicaCopyGrounds(reading).includes(offer.ground);
}

/// Writes the text a pumped tab holds now, T, to `otherPath` by one exclusive create, for a tab whose own path takes no write: the original path, the replica's queue, its failure and its recovery copy are left as they are. Never retried, and never a write over the files route: the caller says what came of it.
///
/// A name that resolves to the tab's own file, as the workspace resolves paths, takes nothing. `offer` is the copy the person was offered before the name was asked (`offerReplicaCopy`): it must still stand once the input is read and the write admitted, or nothing is created and the tab keeps its text and its offer.
export async function exportReplicaCopy(tabId: string, otherPath: string, offer: ReplicaCopyOffer): Promise<ReplicaExport> {
  const tab = liveFileTabById(tabId);
  const hub = hubFor(tabId);
  const pump = pumpFor(tabId);
  if (tab === null || hub === undefined || pump === undefined || replicaReadingOf(tab) === null) {
    return { kind: "refused", why: "no-replica" };
  }
  if (workspaceRelPath(otherPath) === workspaceRelPath(tab.path)) return { kind: "refused", why: "own-file" };
  const lifetime = tab.tabLifetimeId;
  if (untrack(() => replicaExports.has(lifetime))) return { kind: "refused", why: "busy" };
  notePersonWrite(lifetime);
  if (closeRefusesWrite(tab)) return { kind: "refused", why: "held" };
  hub.drainInput();
  if (tabInputAtRisk(tab.id)) return { kind: "refused", why: "input" };
  const text = hub.text();
  if (!offerStands(offer, tab, hub, pump, text)) return { kind: "refused", why: "changed" };
  const loads = tabLoadVersions.get(tab.id);
  // The create goes out only while no close holds the tab, its editor holds no unread input and the offer still stands as the request is handed to fetch: a cold desktop token's read or a refused token's retry takes turns, in which the person can edit the tab, start input the text does not hold yet, or a close can take it.
  const admitted = (): boolean => {
    const now = tabOfLife(tab);
    return now !== null && !closeRefusesWrite(now) && !tabInputAtRisk(now.id) && hubFor(now.id) === hub && pumpFor(now.id) === pump && offerStands(offer, now, hub, pump, hub.text());
  };
  let settle = (): void => {};
  replicaExports.set(lifetime, new Promise<void>((resolve) => (settle = resolve)));
  try {
    await admittedWrite(admitted, () => api.create(otherPath, false, text));
  } catch (e) {
    if (e instanceof WriteNotAdmittedError) {
      const now = tabOfLife(tab);
      if (now !== null && closeRefusesWrite(now)) return { kind: "refused", why: "held" };
      return { kind: "refused", why: now !== null && tabInputAtRisk(now.id) ? "input" : "changed" };
    }
    if (e instanceof UncertainOutcomeError) return { kind: "uncertain" };
    if (e instanceof ApiError && e.status === 409) return { kind: "exists" };
    if (e instanceof ApiError && e.status === 413) return { kind: "too-large" };
    return { kind: "failed", reason: errorText(e) };
  } finally {
    replicaExports.delete(lifetime);
    settle();
  }
  // The tab still holds the copy's text where the person made no edit and the text is the same: a retry of the push whose failure offered the copy steps the hub's revision and changes neither.
  const live = tabOfLife(tab);
  const current = live !== null && hubFor(live.id) === hub && pumpFor(live.id) === pump &&
    tabLoadVersions.get(live.id) === loads && localEditRevision(lifetime) === offer.revision && hub.text() === text &&
    !hub.busy() && !isWriteFenced(lifetime);
  return { kind: "created", current };
}

// ---- a pumped tab's choice, its missing file and its way out ---------------

/// The question a pumped tab's replica asks, as the tab shows it: the tab's life, the load whose text it holds (`installed`, from `tabInstalledLoads`), the hub whose pump holds it, the question, and T as it stood. An answer is taken only while all of them still stand (`answerReplicaQuestion`).
export interface ShownQuestion {
  readonly tabId: string;
  readonly lifetime: string;
  readonly installed: number | undefined;
  readonly hub: Mirror;
  readonly question: Question;
  readonly text: string;
}

/// How an answer to a pumped tab's question ended. `answered`: the choice is in the hub, "adopted" for the other side taken, "push" for T published over it. `refused` changed nothing: no pump of the tab's life and installed load holds the hub shown, or a load of the tab is reading (`no-replica`), a close holds the tab's writes (`held`), the page cannot prove it holds the ids the tab numbers under, as while a doubt is armed (`unowned`), its editor holds input it could not read (`input`), the question or T moved since it was shown (`changed`), no number is free for Keep (`no-number`), or a dropped run's spent record could not be proved (`unproved`). `not-kept`: the text the answer would drop could not be kept on this device, so nothing changed and the question stays; `other` is that text, for the person to copy.
export type ReplicaAnswer =
  | { kind: "answered"; outcome: "adopted" | "push" }
  | { kind: "refused"; why: "no-replica" | "held" | "unowned" | "input" | "changed" | "no-number" | "unproved" }
  | { kind: "not-kept"; other: string };

/// The question the pump of `tabId`'s life asks now, or null where none does. Reactive: it follows the tab's pump and every move of its hub, so a question that appears, takes a newer other side or ends shows at once. The load it is bound to is the one whose text the tab holds: a load that ends installing nothing leaves the hub, the question and this binding as they were, so the question shown is still the one an answer takes.
export function shownReplicaQuestion(tabId: string): ShownQuestion | null {
  const tab = liveFileTabById(tabId);
  if (tab === null) return null;
  const held = replicaOf(tab);
  if (held === null) return null;
  const question = held.hub.replica().question;
  if (question === null) return null;
  return { tabId, lifetime: tab.tabLifetimeId, installed: untrack(() => tabInstalledLoads.get(tabId)), hub: held.hub, question, text: held.hub.text() };
}

/// The person's answer to the question `shown`, in one synchronous step. "mine" (Keep my edits) publishes T over the other side as the question holds it now; "theirs" (Use the current text) takes that side. The answer is taken only where the tab's life, installed load, hub and pump are the ones shown, no load of the tab is reading (one may still install over the hub), no close holds its writes, the page may number the tab's edits (`numberingAllowed`, the fence an ordinary edit meets), its input was all read, and the question and T are the ones shown. The text the answer drops is kept on this device first, as a copy every tab of the path offers for seven days; where it cannot be kept nothing changes. Every retirement the replica has not proved is proved next: under a name the tab holds by writing its spent record, under any other only by a stored record that already covers it; one proved neither way refuses the answer. Only then does Keep at the last number lease a fresh allocator, so a refused answer moves none. The copy of the tab is stored right after the answer goes in, before the pump sends anything.
export function answerReplicaQuestion(choice: "mine" | "theirs", shown: ShownQuestion): ReplicaAnswer {
  return untrack(() => {
    const tab = liveFileTabById(shown.tabId);
    const hub = hubFor(shown.tabId);
    if (tab === null || hub === undefined || hub !== shown.hub || tab.tabLifetimeId !== shown.lifetime || pumpFor(tab.id) === undefined ||
      replicaOf(tab)?.hub !== hub || tabLoadControllers.has(tab.id) || tabInstalledLoads.get(tab.id) !== shown.installed) {
      return { kind: "refused", why: "no-replica" };
    }
    if (closeRefusesWrite(tab)) return { kind: "refused", why: "held" };
    // Either answer moves the replica as an edit does, and Keep may number one: while the page cannot prove the ids it numbers under, nothing is chosen.
    if (!numberingAllowed(tab.tabLifetimeId)) return { kind: "refused", why: "unowned" };
    hub.drainInput();
    if (tabInputAtRisk(tab.id)) return { kind: "refused", why: "input" };
    const r = hub.replica();
    if (r.question !== shown.question || hub.text() !== shown.text) return { kind: "refused", why: "changed" };
    const lifetime = tab.tabLifetimeId;
    // The text the answer drops: the other side for Keep, T for Use the current text.
    const dropped = choice === "mine" ? shown.question.theirs.text.toString() : shown.text;
    const alternative = storeAlternative(tab, dropped, lineageOf(r));
    if (alternative === null) return { kind: "not-kept", other: dropped };
    // An answer retires nothing of its own, so the retirements its step carries are the replica's.
    const proved: Array<{ id: string; upTo: number }> = [];
    for (const s of unprovedRetirements(r)) {
      if (!proveSpentHeld(lifetime, s.id, s.upTo)) {
        // Nothing changed, so the copy of the side not chosen is not one yet.
        removeCopyKey(alternative.key);
        return { kind: "refused", why: "unproved" };
      }
      proved.push(s);
    }
    // Keep at the last number publishes under a fresh allocator the lifetime leases and locks; T equal to the other side publishes nothing. It is leased only once the dropped text is kept and the retirements proved, so an answer refused before this point leaves the lifetime's allocator where it was.
    const needsFresh = choice === "mine" && r.nextSeq >= MAX_SEQ && shown.text !== dropped;
    const freshId = needsFresh ? freshAllocator(lifetime) ?? undefined : undefined;
    const step = resolveQuestion(r, choice, freshId, shown.question);
    if (step.outcome === "ignored") {
      removeCopyKey(alternative.key);
      return { kind: "refused", why: "no-number" };
    }
    let replica = step.replica;
    for (const s of proved) replica = markRetirementSpent(replica, s).replica;
    notePersonWrite(lifetime);
    bumpLocalEdit(lifetime);
    hub.applyStep({ replica, viewChange: step.viewChange, outcome: step.outcome });
    // The pump's kick waits for the end of this turn: the copy goes before anything is sent.
    storeCopyNow(lifetime);
    return { kind: "answered", outcome: step.outcome };
  });
}

/// Whether the pump of `t`'s life holds a file that is gone: its own word (its check proved it absent), or the page's (`fileMissing`).
function replicaFileMissing(t: FileTab): boolean {
  const reading = replicaReadingOf(t);
  return reading !== null && (reading.missing || t.fileMissing !== null);
}

/// Whether the pump of `t`'s life can still speak for its file: it has neither stopped nor found the file gone. A pump that has is past asking, and a read that finds no file marks the tab as a classic tab's does, unless the pump stopped over a move (`pumpStoppedByMove`).
function pumpSpeaksForFile(t: FileTab): boolean {
  const reading = untrack(() => replicaReadingOf(t));
  return reading !== null && reading.stop === null && !reading.missing;
}

/// Whether the pump of `t`'s life stopped over a move (`stop: "moved"`: one it could not verify or follow, or a rename that took its tab off its address) with no proof of its own that the file is gone. Where the file went is unknown, so nothing proves it gone from the tab's path.
function pumpStoppedByMove(t: FileTab): boolean {
  const reading = untrack(() => replicaReadingOf(t));
  return reading?.stop === "moved" && !reading.missing;
}

/// Whether the pump of `t`'s life is still finding out where its file is, or whether it is, or stopped without finding out: a follow of the moved file, a check of whether it is gone, or a stop over a move. Only the check's own missing opens Save here meanwhile, never a word or a mark the page has from elsewhere.
function replicaPlaceUnresolved(t: FileTab): boolean {
  const pump = pumpFor(t.id);
  return replicaReadingOf(t)?.checking === true || (pump !== undefined && pumpBindingOf(t) !== null && pump.following() !== null) || pumpStoppedByMove(t);
}

/// What one read of a Save here's path found after its create was refused because the name is taken or its answer was lost. `absent`: no file is at the path now (the read found none at the tab's own path, with the tab of the same life and renames), and the tab stays missing with its text and copy. `verified` and `asked`: a file is there, and the tab reloaded from it with T kept under the load that verifies a saved file, its own read finding T there (`verified`) or other text, which its first attach answer asks about (`asked`). `unread`: the read or the reload did not settle it (`reason` says why), or the tab moved on meanwhile; the tab, its text and its copy stay as they were.
export type SaveHereProbe =
  | { found: "absent" }
  | { found: "verified" }
  | { found: "asked" }
  | { found: "unread"; reason: string };

/// How a Save here of a pumped tab whose file is gone ended. `verified`: the file was created with T, and the tab reloaded from it, the reload's own read finding T there, under a check of its first attach answer. `asked`: the file was created, but the reload's read found other text, or the person edited T meanwhile: the tab reloaded keeping T, and its first attach answer asks which text to keep. `not-loaded`: the file was created with T, but the tab could not read it back or reload from it (`reason` says why): the tab, its text and its copy stay as they were. `exists` (409) and `uncertain` (the answer was lost, so the create may have landed) read the path once more and say what that found (`probe`): T and its copy stay until a reload settles which text the tab keeps. `too-large` (413) and `failed` keep the tab, its text and its copy as they were. Nothing is created again. `refused` sent nothing: no pump holds the tab (`no-replica`), a create of it is out (`busy`), a close holds its writes (`held`), its editor holds input it could not read (`input`), its file is not gone (`not-missing`), a spent record of a run it holds could not be proved (`unproved`), its copy could not be stored (`not-stored`), the other side of the question it holds could not be kept (`other-not-stored`), the tab moved on while the create waited (`changed`), or a move this page asked for is taking the tab's path away, where the create would put a second file, or its pump is still following the file or checking whether it is gone, or stopped over a move with no proof that the file is gone (`moving`).
export type ReplicaSaveHere =
  | { kind: "verified" }
  | { kind: "asked" }
  | { kind: "not-loaded"; reason: string }
  | { kind: "exists"; probe: SaveHereProbe }
  | { kind: "too-large" }
  | { kind: "uncertain"; probe: SaveHereProbe }
  | { kind: "failed"; reason: string }
  | { kind: "refused"; why: "no-replica" | "busy" | "held" | "input" | "not-missing" | "unproved" | "not-stored" | "other-not-stored" | "changed" | "moving" };

/// Proves spent, under the names the tab of `lifetime` holds, every number its replica queued or retired and storage has not proved, and records each proof in the replica, so no push carries any of those numbers again: what Save here creates holds them already. False where one could not be proved; the proofs before it stay recorded.
function proveRunsSpent(lifetime: string, hub: Mirror): boolean {
  const r = hub.replica();
  const top = new Map<string, number>();
  for (const u of queueOf(r)) if (u.seq > (top.get(u.client) ?? 0)) top.set(u.client, u.seq);
  let next = r;
  let proved = true;
  for (const [id, upTo] of top) {
    if (!proveSpentHeld(lifetime, id, upTo)) {
      proved = false;
      break;
    }
    next = markSpent(next, { id, upTo }).replica;
  }
  if (proved) {
    for (const s of unprovedRetirements(r)) {
      if (!proveSpentHeld(lifetime, s.id, s.upTo)) {
        proved = false;
        break;
      }
      next = markRetirementSpent(next, s).replica;
    }
  }
  if (next !== r) hub.applyStep({ replica: next, viewChange: null, outcome: "spent" });
  return proved;
}

/// Saves T, the text a pumped tab holds, at the tab's own path whose file is gone: one exclusive create carrying all of T, never a write over the files route, never tried again. One per tab life at a time, counted as a write a close waits for (`writesOut`).
///
/// Before the create every run the tab holds is proved spent and its copy stored, so neither the runs nor the create can bring the same edits twice, and T stays kept whatever comes of it. Where the tab holds a question, its other side is kept on this device too, as an answer keeps the side it does not choose: the reload drops it with the replica. That copy stays only once the reload took the tab; otherwise the question still holds that side and the copy goes. The create goes out only while the tab, its load, hub and pump, T and the count of the person's edits are what they were, no close holds the tab, its input was all read and no move this page asked for is taking its path away (`leavesByOwnMove`). A create refused as too large (413) or failed keeps the tab, its text and its copy as they were; one refused because the name is taken (409), or whose answer was lost, reads the path as below.
///
/// On 201 the file is read back whole, once, by the reload itself: a load reserved to verify it (`loadTabContent`'s `verify`), with the tab's text kept. Where that read fails, finds the file gone again, or the tab cannot reload from it, the outcome says the file was created and the tab kept its text (`not-loaded`), never that nothing was written. Otherwise the replica numbers under a fresh allocator, and its pump checks the first attach answer against T, so a change of the file before that answer asks rather than being taken, even where T is empty or nothing was queued. What the reload's read finds decides the outcome: where it found other text, or the person edited T meanwhile, the reload keeps the latest T over no server base and its first attach answer asks which text to keep (`asked`).
///
/// A create refused because the name is taken (409), or whose answer was lost, says nothing of what the path holds: the lost one may have created the file with T. So the path is read once, by the same verifying reload, bound to the tab's life, path and renames. No file there keeps the tab missing with T and its copy; a file there is taken as one this create made is, verified against T, so other text asks with T kept until the person settles it. A read that answers after the tab moved on changes nothing.
export async function saveMissingReplicaHere(tabId: string): Promise<ReplicaSaveHere> {
  const tab = liveFileTabById(tabId);
  const hub = hubFor(tabId);
  const pump = pumpFor(tabId);
  if (tab === null || hub === undefined || pump === undefined || replicaReadingOf(tab) === null) {
    return { kind: "refused", why: "no-replica" };
  }
  const lifetime = tab.tabLifetimeId;
  if (untrack(() => replicaExports.has(lifetime))) return { kind: "refused", why: "busy" };
  notePersonWrite(lifetime);
  if (closeRefusesWrite(tab)) return { kind: "refused", why: "held" };
  hub.drainInput();
  if (tabInputAtRisk(tab.id)) return { kind: "refused", why: "input" };
  if (untrack(() => replicaPlaceUnresolved(tab))) return { kind: "refused", why: "moving" };
  if (!untrack(() => replicaFileMissing(tab))) return { kind: "refused", why: "not-missing" };
  const path = tab.path;
  // The server's session at a path this page's own move is taking away says the file is gone before the move is answered. The file is where the move puts it, so nothing is proved spent, stored or created for the path it left.
  if (leavesByOwnMove(path)) return { kind: "refused", why: "moving" };
  const loads = tabLoadVersions.get(tabId);
  const renames = renamesFollowed(tabId);
  const binding = pumpBindingOf(tab);
  const text = hub.text();
  const revision = localEditRevision(lifetime);
  if (!proveRunsSpent(lifetime, hub)) return { kind: "refused", why: "unproved" };
  if (!storeCopyNow(lifetime).stored) return { kind: "refused", why: "not-stored" };
  const question = hub.replica().question;
  const alternative = question === null ? null : storeAlternative(tab, question.theirs.text.toString(), lineageOf(hub.replica()));
  if (question !== null && alternative === null) return { kind: "refused", why: "other-not-stored" };
  let reloaded = false;
  // The tab at the file the create named, under the pump that held T then: of the same life, hub, pump and path, with no rename followed since (a tab renamed away and back is at the file the second rename moved there).
  const sameFile = (now: FileTab | null): now is FileTab =>
    now !== null && now.path === path && hubFor(now.id) === hub && pumpFor(now.id) === pump && pumpBindingOf(now) === binding &&
    renamesFollowed(now.id) === renames;
  // The tab as the create found it: at the same file, with no load begun since.
  const bound = (now: FileTab | null): now is FileTab => sameFile(now) && tabLoadVersions.get(now.id) === loads;
  const admitted = (): boolean => {
    const now = tabOfLife(tab);
    return bound(now) && !closeRefusesWrite(now) && !tabInputAtRisk(now.id) && localEditRevision(lifetime) === revision &&
      hub.text() === text && untrack(() => replicaFileMissing(now) && !replicaPlaceUnresolved(now)) && !leavesByOwnMove(path);
  };
  // The reload that verifies the file at the path against T, the text the tab holds as it installs, for a file the create made or one a refused create may have found there. Its read is the one read of the path, and what it found decides: T there (`verified`), other text, which its first attach answer asks about with T kept (`asked`), or no file (`absent`). Otherwise the tab stays as it was, for the reason given.
  const verifyFile = async (): Promise<"verified" | "asked" | "absent" | { reason: string }> => {
    const now = tabOfLife(tab);
    if (!bound(now)) return { reason: "the tab changed meanwhile" };
    if (closeRefusesWrite(now)) return { reason: "a close holds this tab's writes" };
    hub.drainInput();
    if (tabInputAtRisk(now.id)) return { reason: "the editor is still taking input" };
    let holds = false;
    let failure = "";
    const end = await loadTabContent(now.id, path, undefined, undefined, true, undefined, false, false, {
      read: (found) => (holds = found),
      failed: (why) => (failure = why),
    });
    switch (end) {
      case "installed":
        reloaded = true;
        return holds ? "verified" : "asked";
      case "edited":
        return { reason: "the editor is still taking input" };
      case "ineligible":
        return { reason: "live editing cannot load this file" };
      case "missing":
        // The load says so only of the path the tab is at, with no rename followed while it read and no move of this page taking the path away. It says nothing of a tab whose hub or pump went meanwhile: the read was asked for the text they held.
        return sameFile(tabOfLife(tab)) ? "absent" : { reason: "the tab changed meanwhile" };
      case "failed":
        return { reason: `reading it failed (${failure})` };
      default:
        return { reason: "the tab changed meanwhile" };
    }
  };
  // After a create refused as taken or left unanswered: what the one read of the path found. Any failure but a file's absence says nothing either way.
  const probe = async (): Promise<SaveHereProbe> => {
    const end = await verifyFile();
    return typeof end === "string" ? { found: end } : { found: "unread", reason: end.reason };
  };
  let settle = (): void => {};
  replicaExports.set(lifetime, new Promise<void>((resolve) => (settle = resolve)));
  try {
    try {
      await admittedWrite(admitted, () => api.create(path, false, text));
    } catch (e) {
      if (e instanceof WriteNotAdmittedError) {
        const now = tabOfLife(tab);
        if (now !== null && closeRefusesWrite(now)) return { kind: "refused", why: "held" };
        if (leavesByOwnMove(path) || (now !== null && untrack(() => replicaPlaceUnresolved(now)))) return { kind: "refused", why: "moving" };
        return { kind: "refused", why: now !== null && tabInputAtRisk(now.id) ? "input" : "changed" };
      }
      if (e instanceof UncertainOutcomeError) return { kind: "uncertain", probe: await probe() };
      if (e instanceof ApiError && e.status === 409) return { kind: "exists", probe: await probe() };
      if (e instanceof ApiError && e.status === 413) return { kind: "too-large" };
      return { kind: "failed", reason: errorText(e) };
    }
    // From here the file holds T: what keeps the tab from reloading is said against a create that landed.
    const notLoaded = (reason: string): ReplicaSaveHere => ({ kind: "not-loaded", reason });
    const end = await verifyFile();
    if (end === "absent") return notLoaded("the file was gone again when the tab read it");
    return typeof end === "string" ? { kind: end } : notLoaded(end.reason);
  } finally {
    // Nothing replaced the replica, so the question still holds its other side.
    if (alternative !== null && !reloaded) removeCopyKey(alternative.key);
    replicaExports.delete(lifetime);
    settle();
  }
}

/// The text a search for a gone file's new place starts from: the tab's first line of 8 characters or more, trimmed and cut at 80, as the classic missing panel seeds it. A pumped tab's is read from T. Null where no line is long enough or no tab is open under `tabId`.
export function missingTextFragment(tabId: string): string | null {
  const tab = liveFileTabById(tabId);
  if (tab === null) return null;
  const hub = untrack(() => hubFor(tabId));
  return missingFragment(hub !== undefined ? hub.text() : tab.content || tab.saved);
}

/// The way out for a pumped tab that waits: on another window's name (`suspended`), on a name its pump wants before it sends, or for a fresh allocator none can give. Its text is kept as a copy of its own with its whole lineage (`keepTextAsCopy`), then the tab reloads from the file, giving up its replica; the copy is offered at the path. "waiting" while a record cannot be proved yet: the copy stays and the next call reuses it. A failure keeps the tab and T as they were. "refused" changed nothing: no pump holds the tab, it does not wait, a close holds its writes, or its editor holds input it could not read. Never sends the waiting edits.
export function keepReplicaTextAsCopy(tabId: string): "kept" | "waiting" | CopyFailure | "refused" {
  return untrack(() => {
    const tab = liveFileTabById(tabId);
    const hub = hubFor(tabId);
    const reading = tab === null ? null : replicaReadingOf(tab);
    if (tab === null || hub === undefined || reading === null) return "refused";
    // A wait for a name holds back only work there is: with none the tab is saved and has nothing to escape.
    const waits = reading.awaitingOwner !== null && reading.status !== "saved";
    const gated = copyStatus(tab.tabLifetimeId).suspended || waits || reading.sizeBlocked === "no-allocator";
    if (!gated || closeRefusesWrite(tab)) return "refused";
    hub.drainInput();
    if (tabInputAtRisk(tab.id)) return "refused";
    const kept = keepTextAsCopy(tab.tabLifetimeId);
    if (kept !== "kept") return kept;
    notePersonWrite(tab.tabLifetimeId);
    void loadTabContent(tab.id, tab.path, undefined, undefined, true);
    return "kept";
  });
}

/// Snapshot a tab so ANOTHER window can rebuild it. See adoptCrossWindowTab
/// for why this rides the session serializer.
export function crossWindowTabSnapshot(t: Tab): SerTab {
  // `terminalSessions` is off: a terminal is snapshotted by
  // crossWindowTerminalSnapshot instead, and the kinds routed through here
  // have no session to preserve.
  return serializeTab(t, false, {});
}

/// Snapshot a terminal so ANOTHER window can rebuild it, riding the session
/// serializer for the reason adoptCrossWindowTab gives: a moved tab is
/// reconstructed by exactly the code a reload runs.
///
/// `terminalSessions` is ON, unlike the view-state kinds above. A move
/// preserves the live shell, so what the target needs is what a reload of a
/// reattaching session restores: the shell profile, the negotiated keyboard
/// protocol, the Rich Prompt draft with its caret, height and bubble
/// visibility, a still-queued prompt, and a pending Team Work configuration.
/// The session id rides the wire object beside this snapshot rather than only
/// inside it, because a window on an older build sends no snapshot at all and
/// its terminal still has to arrive.
export function crossWindowTerminalSnapshot(t: TerminalTab): SerTab {
  return serializeTab(t, false, { terminalSessions: true });
}

/// Every field a `TerminalTab` declares, each marked carry or drop for a move
/// to another window. The mapped type is the point: a field added to
/// `TerminalTab` without a line here does not compile, so every field's
/// disposition is a decision someone wrote down rather than whatever the
/// payload happened to include.
///
/// The table is the decision; `crossWindowTerminalSnapshot` is the mechanism,
/// and it carries a field exactly when the session payload does. The two are
/// held together by the move's own test, which reads every name from here and
/// asserts it against a real payload and the tab rebuilt from it, so a line
/// that disagrees with the serializer fails there.
///
/// Three carried fields do not reach the target through the snapshot: the live
/// session id and the environment provenance and working directory beside it
/// ride the wire object, where `reattachTerminalInPane` reads them.
export const TERMINAL_MOVE_DECISIONS: Record<
  keyof TerminalTab,
  "carry" | "drop"
> = {
  controlledTerminal: "carry",
  cwd: "carry",
  group: "carry",
  keyboardProtocol: "carry",
  keyboardProtocolGeneration: "carry",
  kind: "carry",
  inspectorOpen: "carry",
  inspectorWidth: "carry",
  pendingPrompt: "carry",
  profile: "carry",
  richPromptCaret: "carry",
  richPromptDraftPath: "carry",
  richPromptHeight: "carry",
  /// The spawn-agents dialog's config draft, verbatim, so the dialog reopens
  /// over the terminal in its new window with what the user was editing. A
  /// member's `env` rides in it, as it already does in the on-disk session
  /// blob this snapshot comes from.
  teamWorkPending: "carry",
  terminalEnvTabName: "carry",
  terminalSessionId: "carry",
  title: "carry",
  // Dropped on purpose, in groups. The receiving window mints the tab's
  // identity, so a move can never collide with a tab already live there and
  // the timestamp says when this window built it.
  createdAt: "drop",
  id: "drop",
  // Fan-out membership is per-window: the target's roster sync decides who
  // this terminal broadcasts to, and a carried target list would name tab ids
  // from the window the terminal just left.
  broadcastEnabled: "drop",
  broadcastTargetIds: "drop",
  cliCommandPending: "drop",
  cliReloadNotice: "drop",
  // Server-owned: this window's attach prelude and its `session` frame are
  // authoritative for these fields and replace whatever the tab holds,
  // including with nothing. Carrying the source window's reading would put a
  // value on screen that this window never measured, for as long as it takes
  // the first frame to arrive.
  queueDepth: "drop",
  programStatus: "drop",
  terminalProgram: "drop",
  tmuxConsent: "drop",
  tmuxPane: "drop",
  tmuxHostGrid: "drop",
  submitAgent: "drop",
  terminalActivity: "drop",
  terminalActivityPulsing: "drop",
  terminalEnvTabGroup: "drop",
  // Local and never authoritative: a rename the user is typing, a proposal
  // waiting on the server, the error from the last one, and the two dismissal
  // marks for the stale-environment prompt. None of them survive a reload
  // either.
  terminalMetadataDraft: "drop",
  terminalMetadataError: "drop",
  terminalMetadataPending: "drop",
  terminalEnvNamePromptDismissed: "drop",
  terminalEnvPromptDismissedFor: "drop",
  // A provisional label the registry has already settled, a first line the
  // source shell has already been given, and the two spawn overrides, which
  // belong to creating a session rather than to moving a running one. The
  // attach prelude clears both overrides on the source as well, their values
  // being potentially sensitive.
  pendingGlobalName: "drop",
  seedInput: "drop",
  spawnCommand: "drop",
  spawnEnv: "drop",
  // This window's masking of this terminal: the terminal seeds its own choice
  // from the preference as it starts in the target window, where no masker
  // of its has failed.
  secretMasking: "drop",
  secretMaskingFailed: "drop",
};

/// Rebuild a tab from another window's snapshot and append it to `paneId`.
///
/// The view-state kinds (graph, file browser, dashboard) cross a window
/// boundary through the SESSION serializer rather than a bespoke drag payload:
/// a moved tab is reconstructed by exactly the code a reload runs, so its
/// fidelity is whatever a reload already guarantees, and a newly persisted
/// field has to be taught to one mapping instead of two that silently drift.
/// The tab arrives with a freshly minted id (the restore path mints one), so a
/// move can never collide with an id already live in the target window.
///
/// Returns null when the snapshot names a kind this build cannot rebuild - a
/// peer window on a different version. The caller must treat null as a refused
/// drop and leave the source tab alone, or the tab is lost in transit.
export function adoptCrossWindowTab(paneId: string, sertab: SerTab): Tab | null {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  let tab: Tab;
  switch (sertab.k) {
    case "g":
      tab = restoreGraphTabFromSer(sertab);
      break;
    case "b":
      tab = restoreBrowserTabFromSer(sertab);
      break;
    case "d":
      tab = restoreDashboardTabFromSer(sertab);
      break;
    case "v": {
      const restored = restoreVncTabFromSer(sertab);
      if (!restored) return null;
      tab = restored;
      break;
    }
    default:
      return null;
  }
  const side = paneSide(node);
  mutablePaneTabs(node, side).push(tab);
  setPaneActiveTabId(node, tab.id, side);
  node.side = side;
  layout.activePaneId = node.id;
  return tab;
}

function restoreFileTabFromSer(sertab: SerTab): FileTab {
  // Recompute fileKind from the path. Cheaper than persisting
  // it (the hash already carries the path) and keeps a session
  // restored after a chan upgrade aligned with the current
  // classifier instead of a stale snapshot.
  const restoredPath = pathOfSer(sertab);
  const restoredPathKind = classifyPath(restoredPath);
  const restoredFileKind: FileKind =
    restoredPathKind === "document" || restoredPathKind === "text"
      ? restoredPathKind
      : "document";
  return {
    kind: "file",
    fileKind: restoredFileKind,
    id: id("tab"),
    // A saved layout holds no lifetime: the restored tab is a new life.
    tabLifetimeId: newUuid(),
    path: restoredPath,
    content: "",
    saved: "",
    savedMtime: null,
    savedMtimeNs: null,
    authorityVersion: null,
    authorityEpoch: null,
    diskConflicted: false,
    // Trust the persisted mode when it is a valid pair for
    // this tab's path; otherwise fall back to the default.
    // Guards: a markdown-only "wysiwyg" mode persisted for a
    // .py file restores to source; a "pretty" persisted for a
    // non-JSON text file restores to source.
    mode: validateRestoredMode(sertab.m, restoredPath, restoredFileKind),
    loading: true,
    error: null,
    fileMissing: null,
    inspectorOpen: !!sertab.o,
    outlineOpen: !!sertab.ol && tabHasOutline({ path: restoredPath, fileKind: restoredFileKind }),
    slidePreview: {
      open: sertab.spo === 1,
      index: clampSlidePreviewIndex(
        typeof sertab.sp === "number" ? sertab.sp : 0,
      ),
      mode: sertab.spm === "p" ? "play" : "preview",
    },
    // Restore the user-toggled read mode if it was persisted.
    // fsWritable is NOT carried in the session payload - it's
    // a disk property; the first loadTabContent refreshes it
    // (and an `!fsWritable` will dominate even if readMode is
    // false, so we don't need to fake it here).
    readMode: sertab.r === 1,
    fsWritable: true,
    // Absent means the device's default; `s: 1` shown, `s: 0` hidden.
    styleToolbarOpen: sertab.s === 1 ? true : sertab.s === 0 ? false : null,
    // Default-on. `h: 0` in the hash means user disabled
    // highlight on this tab; any other value (absent / 1)
    // restores to default-on.
    syntaxHighlight: sertab.h !== 0,
    highlightTrailingWhitespace: false,
    codeBlocksCollapsed: false,
    // Restored caret rides through to the editor via tab.caret;
    // the editor lands it once content finishes loading.
    caret:
      Array.isArray(sertab.c) && sertab.c.length === 2
        ? { from: sertab.c[0], to: sertab.c[1] }
        : undefined,
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
    ...(typeof sertab.ow === "number" && sertab.ow > 0
      ? { outlineWidth: sertab.ow }
      : {}),
  };
}

/// Where a restore finds the server session of a terminal tab that carries no
/// id of its own, as no URL hash does: saved layouts in priority order, then
/// the live sessions bound to this window.
export type TerminalGraft = {
  layouts: (SerNode | null)[];
  roster?: { id: string; name: string }[];
};

function serializedTerminals(node: SerNode | null): SerTab[] {
  return serializedLeaves(node)
    .flatMap((leaf) => [...leaf.t, ...(leaf.bt ?? [])])
    .filter((tab) => tab.k === "t");
}

function serializedTerminalName(tab: SerTab): string {
  return tab.n?.trim() || "Terminal";
}

/// Pair each terminal of `s` without a session id with the saved entry it
/// restores from, by name: a terminal tab's title is its session's name,
/// which a registry keeps unique, while a hash, a reload snapshot and a blob
/// a peer wrote can each hold the tabs in other panes and orders. Sources are
/// read in order and each session id is taken once, a tab restored with its
/// own id holding that id; among tabs of one name the k-th takes the k-th
/// entry still free. An entry without an id lends its other fields when no
/// source holds an id for the tab.
function terminalGraftLenders(s: SerNode, graft: TerminalGraft | null): Map<SerTab, SerTab> {
  const lenders = new Map<SerTab, SerTab>();
  if (!graft) return lenders;
  const restored = serializedTerminals(s);
  const taken = new Set(restored.flatMap((tab) => (tab.tsid ? [tab.tsid] : [])));
  const pending = restored.filter((tab) => !tab.tsid);
  const idless = new Map<SerTab, SerTab>();
  const sources: SerTab[][] = [
    ...graft.layouts.map(serializedTerminals),
    (graft.roster ?? []).map(({ id, name }): SerTab => ({ k: "t", n: name, tsid: id })),
  ];
  for (const source of sources) {
    const byName = new Map<string, SerTab[]>();
    for (const entry of source) {
      const name = serializedTerminalName(entry);
      byName.set(name, [...(byName.get(name) ?? []), entry]);
    }
    for (const tab of pending) {
      if (lenders.has(tab)) continue;
      const entries = byName.get(serializedTerminalName(tab)) ?? [];
      const index = entries.findIndex((entry) => !entry.tsid || !taken.has(entry.tsid));
      if (index < 0) continue;
      const [entry] = entries.splice(index, 1);
      if (entry!.tsid) {
        taken.add(entry!.tsid);
        lenders.set(tab, entry!);
      } else if (!idless.has(tab)) {
        idless.set(tab, entry!);
      }
    }
  }
  for (const [tab, entry] of idless) {
    if (!lenders.has(tab)) lenders.set(tab, entry);
  }
  return lenders;
}

/// Replace the live layout with the deserialized tree, then kick off a
/// content load for every tab. The DOM updates as content arrives;
/// tabs initially appear in a "loading..." state. A terminal without a
/// session id takes one, with its session-only fields, from `graft`.
export async function restoreLayout(
  s: SerNode,
  graft: TerminalGraft | null = null,
  cliReloadBits?: unknown,
): Promise<void> {
  // Clear current state.
  for (const k of Object.keys(layout.nodes)) delete layout.nodes[k];
  layout.focusColor = restoreFocusColor(s.wc ?? graft?.layouts.find((saved) => saved?.wc)?.wc);

  let activePaneId: string | null = null;
  const tabsToLoad: { paneId: string; tabId: string; path: string }[] = [];
  const lenders = terminalGraftLenders(s, graft);
  const terminalCount = serializedLeaves(s).reduce(
    (count, leaf) => count + [...leaf.t, ...(leaf.bt ?? [])].filter((tab) => tab.k === "t").length,
    0,
  );
  const validCliReloadBits =
    Array.isArray(cliReloadBits) &&
    cliReloadBits.length === terminalCount &&
    cliReloadBits.every((bit) => bit === 0 || bit === 1 || bit === 2)
      ? (cliReloadBits as number[])
      : null;
  let cliReloadIndex = 0;

  function build(node: SerNode): string {
    if (node.k === "l") {
      const p: LeafNode = {
        kind: "leaf",
        id: id("pane"),
        tabs: [],
        activeTabId: null,
      };
      const restoreTabsForSide = (
        side: PaneSide,
        serializedTabs: SerTab[],
      ): void => {
        const targetTabs = mutablePaneTabs(p, side);
        for (const sertab of serializedTabs) {
          const kind = sertab.k ?? "f";
          if (kind === "t") {
            const savedTerm = lenders.get(sertab);
            const tab = restoreTerminalTabFromSer(sertab, savedTerm);
            const cliReloadBit = validCliReloadBits?.[cliReloadIndex++];
            if (cliReloadBit === 1) tab.cliCommandPending = true;
            if (cliReloadBit === 2 || (cliReloadBit === 1 && !tab.terminalSessionId)) {
              tab.cliReloadNotice = true;
              tab.cliCommandPending = false;
            }
            targetTabs.push(tab);
            if (sertab.a) setPaneActiveTabId(p, tab.id, side);
            // Reshow the bubble so the restored queued message is visible +
            // actionable without re-toggling Cmd+Shift+P (GAP 2).
            if (sertab.rpv ?? savedTerm?.rpv) showRichPromptForTab(tab.id);
            if (sertab.rpt ?? savedTerm?.rpt) setRichPromptToolbarOpen(tab.id, true);
            continue;
          }
          if (kind === "g" || kind === "b" || kind === "d" || kind === "x" || kind === "v") {
            const tab =
              kind === "g"
                ? restoreGraphTabFromSer(sertab)
                : kind === "b"
                  ? restoreBrowserTabFromSer(sertab)
                  : kind === "d"
                    ? restoreDashboardTabFromSer(sertab)
                    : kind === "x"
                      ? restoreExtensionTabFromSer(sertab)
                      : restoreVncTabFromSer(sertab);
            if (!tab) continue;
            targetTabs.push(tab);
            if (sertab.a) setPaneActiveTabId(p, tab.id, side);
            continue;
          }
          // Settings ("s") and health ("h") are overlays; silently
          // drop their saved tab entries when restoring a session.
          if (kind !== "f") continue;
          const tab = restoreFileTabFromSer(sertab);
          targetTabs.push(tab);
          if (sertab.a) setPaneActiveTabId(p, tab.id, side);
          if (tab.path) {
            tabsToLoad.push({ paneId: p.id, tabId: tab.id, path: tab.path });
          }
        }
      };
      restoreTabsForSide("a", node.t);
      restoreTabsForSide("b", node.bt ?? []);
      // If no tab was marked active but there are tabs, focus the first.
      if (!p.activeTabId && p.tabs.length > 0) p.activeTabId = p.tabs[0]!.id;
      if (!p.bActiveTabId && (p.bTabs?.length ?? 0) > 0) {
        p.bActiveTabId = p.bTabs![0]!.id;
      }
      if (node.ht) p.theme = node.ht === "d" ? "dark" : "light";
      p.side = node.sb ? "b" : "a";
      layout.nodes[p.id] = p;
      if (node.f) activePaneId = p.id;
      return p.id;
    }
    const split: SplitNode = {
      kind: "split",
      id: id("split"),
      direction: node.d === "r" ? "row" : "column",
      a: build(node.a),
      b: build(node.b),
      ratio: typeof node.r === "number" ? node.r : 0.5,
    };
    layout.nodes[split.id] = split;
    return split.id;
  }

  layout.rootId = build(s);
  layout.activePaneId = activePaneId ?? firstLeafId(layout.rootId);
  reapTabDocs(liveFileTabIds());

  // Load all tab contents in parallel; failures land in tab.error.
  await Promise.all(
    tabsToLoad.map((t) => loadTabContent(t.tabId, t.path)),
  );
}

/// Result of `reconcileLayout`. "applied": the remote snapshot was
/// structurally congruent with the live tree and its shared fields were
/// applied without keeping or refusing anything. "diverged": the live
/// tree kept a dirty or mid-save file tab the peer closed, or refused a peer
/// terminal without a session id that cannot be attached. The caller keys
/// echo suppression on this: applied -> pre-seed the session-save dedupe
/// snapshot so the trailing local save no-ops; diverged -> push back what the
/// window holds, or record an apply of nothing when it holds nothing.
/// "deferred" means an active Pane Mode transaction retained the conflicting
/// snapshot for Escape and neither reconciliation nor save-back may run yet.
export type ReconcileResult = "applied" | "diverged" | "deferred";

/// Non-destructive sibling of `restoreLayout` for live co-view sync:
/// apply a peer's persisted layout snapshot onto the LIVE tree without
/// remounting matched tabs, so unsaved editors and running terminals
/// survive.
///
/// Applied from remote: the pane tree (splits, directions, ratios), the
/// tab set per pane side, pane A/B side visibility, per-Hybrid theme
/// overrides, the window focus color, and terminal titles. Tabs are
/// matched TREE-WIDE by stable identity -- terminals by `tsid` (with an
/// ordinal fallback for structure-only blobs that omit session ids),
/// files by path + ordinal, graph/browser/dashboard by kind + ordinal, and
/// extensions by stable extension id + ordinal --
/// so a matched live tab OBJECT moves to its remote position, including
/// across panes (the keyed component salvage local drag-move relies on).
/// Remote tabs with no live match are created via the restore
/// constructors; a remote terminal without a `tsid` is skipped (a sync
/// never spawns a PTY; the peer's next save carries the id). Before
/// closing a file tab absent from the remote, flush its pending editor
/// edits; this can update its buffer and send live scene deltas. Dirty
/// file tabs (content !== saved) and tabs mid-save stay in their pane
/// (or park in the focused pane when theirs was rebuilt away).
///
/// Never applied from remote: active markers `a`, focus `f`, carets,
/// scroll, read mode. Each co-viewer keeps its own view; local active
/// tabs and pane focus survive whenever their objects do, falling back
/// to the remote markers only when the local target vanished.
export function reconcileLayout(remote: SerNode): ReconcileResult {
  if (paneModeDeferRemoteLayout(remote)) return "deferred";
  const ctx: ReconcileCtx = {
    diverged: false,
    remoteFocusPaneId: null,
    toLoad: [],
    parked: [],
    match: matchRemoteTabs(remote),
    materialized: new Map(),
  };
  layout.rootId = reconcileNode(remote, layout.rootId, ctx);
  // `wc` is stamped on the root node only. A nonempty blue layout carries
  // `wc: "b"`; absence still reads as blue.
  layout.focusColor = restoreFocusColor(remote.wc);
  // Focus overlay: local focus wins while its pane survives; when the
  // pane was rebuilt away, fall back to the remote focus marker, then
  // the first leaf.
  const focused = layout.nodes[layout.activePaneId];
  if (!focused || focused.kind !== "leaf") {
    layout.activePaneId = ctx.remoteFocusPaneId ?? firstLeafId(layout.rootId);
  }
  // Park protected tabs whose pane was rebuilt away in the focused pane
  // (their owner keeps them visible; the save-back returns them to the
  // peer).
  if (ctx.parked.length > 0) {
    const target = layout.nodes[layout.activePaneId];
    if (target?.kind === "leaf") {
      mutablePaneTabs(target).push(...ctx.parked);
      if (!paneActiveTabId(target)) {
        setPaneActiveTabId(target, ctx.parked[0]!.id);
      }
    }
  }
  // Only once the tree is whole: during the walk a parked tab, or one matched
  // into another pane, is out of the layout for a moment and keeps its hub.
  reapTabDocs(liveFileTabIds());
  // Load content for created file tabs; failures land in tab.error.
  for (const t of ctx.toLoad) {
    void loadTabContent(t.tabId, t.path);
  }
  return ctx.diverged ? "diverged" : "applied";
}

type ReconcileCtx = {
  diverged: boolean;
  remoteFocusPaneId: string | null;
  toLoad: { paneId: string; tabId: string; path: string }[];
  /// Protected tabs whose live pane did not survive a subtree rebuild.
  parked: Tab[];
  match: TabMatch;
  /// SerTab -> live tab for everything placed this apply (matched OR
  /// created); the per-side active fallback resolves remote `a` markers
  /// through it.
  materialized: Map<SerTab, Tab>;
};

type TabMatch = {
  byRemote: Map<SerTab, Tab>;
  consumed: Set<Tab>;
};

/// Flush pending editor edits before checking whether a file tab holds text
/// that may be its only copy, or a write in flight, and must survive
/// reconciliation. The flush can update the buffer and send live scene
/// deltas. A loading tab holds its text until its load's install, so text it
/// holds past its base, or its unsaved mark, protects it as a dirty tab's
/// does; so does a missing file's text and a gone draft's, saved or not
/// (`holdsOnlyCopyText`).
function reconcileProtectedTab(t: Tab): boolean {
  if (t.kind === "file") sendTabEdits(t.id);
  return (
    t.kind === "file" &&
    (savingTabs.has(t.tabLifetimeId) || holdsOnlyCopyText(t))
  );
}

function liveLeavesInOrder(nodeId: string, out: LeafNode[] = []): LeafNode[] {
  const n = layout.nodes[nodeId];
  if (!n) return out;
  if (n.kind === "leaf") {
    out.push(n);
    return out;
  }
  liveLeavesInOrder(n.a, out);
  liveLeavesInOrder(n.b, out);
  return out;
}

/// Tree-wide identity matching between the remote snapshot's tabs and
/// the live tabs. Terminals match by `tsid` first (the PTY is the
/// identity); remaining remote terminals WITHOUT a tsid fall back to
/// ordinal order against unclaimed live terminals, so a peer's
/// transient structure-only blob (serialized before its terminals
/// reconnected) does not close every live terminal here. Files match by
/// path in ordinal order (dup paths pair up nth-to-nth); graph, browser,
/// and dashboard tabs by kind in ordinal order; extension tabs by extension
/// id in ordinal order. Tree-wide (not per-pane)
/// so a tab the peer moved across panes matches its live object and
/// moves instead of close-and-recreate.
function matchRemoteTabs(remote: SerNode): TabMatch {
  const remoteTabs = serializedLeaves(remote).flatMap((l) => [
    ...l.t,
    ...(l.bt ?? []),
  ]);
  const liveTabs = liveLeavesInOrder(layout.rootId).flatMap((l) => [
    ...l.tabs,
    ...(l.bTabs ?? []),
  ]);
  const byRemote = new Map<SerTab, Tab>();
  const consumed = new Set<Tab>();

  const byTsid = new Map<string, TerminalTab>();
  for (const t of liveTabs) {
    if (t.kind === "terminal" && t.terminalSessionId) {
      byTsid.set(t.terminalSessionId, t);
    }
  }
  for (const st of remoteTabs) {
    if ((st.k ?? "f") !== "t" || !st.tsid) continue;
    const hit = byTsid.get(st.tsid);
    if (hit && !consumed.has(hit)) {
      byRemote.set(st, hit);
      consumed.add(hit);
    }
  }

  const fileQueues = new Map<string, FileTab[]>();
  const kindQueues = new Map<string, Tab[]>();
  const termQueue: TerminalTab[] = [];
  for (const t of liveTabs) {
    if (consumed.has(t)) continue;
    if (t.kind === "file") {
      const q = fileQueues.get(t.path);
      if (q) q.push(t);
      else fileQueues.set(t.path, [t]);
    } else if (t.kind === "terminal") {
      termQueue.push(t);
    } else {
      const key =
        t.kind === "graph"
          ? "g"
          : t.kind === "browser"
            ? "b"
            : t.kind === "dashboard"
              ? "d"
              : t.kind === "vnc"
                ? `v:${t.target.kind === "unix" ? `u:${t.target.path}` : `t:${t.target.host}:${t.target.port}`}`
                : `x:${t.extensionId}`;
      const q = kindQueues.get(key);
      if (q) q.push(t);
      else kindQueues.set(key, [t]);
    }
  }
  const take = <T extends Tab>(q: T[] | undefined): T | undefined => {
    const hit = q?.find((t) => !consumed.has(t));
    if (hit) consumed.add(hit);
    return hit;
  };
  for (const st of remoteTabs) {
    if (byRemote.has(st)) continue;
    const kind = st.k ?? "f";
    if (kind === "t") {
      // A remote tsid with no live counterpart creates a reattach tab
      // later; only tsid-less remote terminals match ordinally.
      if (st.tsid) continue;
      const hit = take(termQueue);
      if (hit) byRemote.set(st, hit);
      continue;
    }
    if (kind === "f") {
      const hit = take(fileQueues.get(pathOfSer(st)));
      if (hit) byRemote.set(st, hit);
      continue;
    }
    if (kind === "g" || kind === "b" || kind === "d" || kind === "x" || kind === "v") {
      const key =
        kind === "x"
          ? `x:${st.xi ?? ""}`
          : kind === "v"
            ? `v:${st.vu ? `u:${st.vu}` : `t:${st.vh ?? ""}:${st.vp ?? 5900}`}`
            : kind;
      const hit = take(kindQueues.get(key));
      if (hit) byRemote.set(st, hit);
    }
  }
  return { byRemote, consumed };
}

/// Walk the remote and live trees together. A live node of the same
/// shape (leaf, or split with the same direction) is kept in place, its
/// id and object identity intact; a shape mismatch rebuilds that subtree
/// from the remote, salvaging matched live tab objects into the new
/// panes and parking protected leftovers. Returns the (kept or new) node
/// id for the parent to reference.
function reconcileNode(
  remoteNode: SerNode,
  liveId: string | null,
  ctx: ReconcileCtx,
): string {
  const live = liveId ? layout.nodes[liveId] : undefined;
  if (remoteNode.k === "s") {
    const direction = remoteNode.d === "r" ? "row" : "column";
    if (live?.kind === "split" && live.direction === direction) {
      // Serialization omits `r` near the 50/50 default, so absence
      // means the peer's split sits at (or rounded to) even.
      live.ratio = typeof remoteNode.r === "number" ? remoteNode.r : 0.5;
      live.a = reconcileNode(remoteNode.a, live.a, ctx);
      live.b = reconcileNode(remoteNode.b, live.b, ctx);
      return live.id;
    }
    releaseSubtree(liveId, ctx);
    const split: SplitNode = {
      kind: "split",
      id: id("split"),
      direction,
      a: reconcileNode(remoteNode.a, null, ctx),
      b: reconcileNode(remoteNode.b, null, ctx),
      ratio: typeof remoteNode.r === "number" ? remoteNode.r : 0.5,
    };
    layout.nodes[split.id] = split;
    return split.id;
  }
  if (live?.kind === "leaf") {
    reconcileLeafTabs(remoteNode, live, ctx);
    applyLeafChrome(remoteNode, live);
    if (remoteNode.f) ctx.remoteFocusPaneId = live.id;
    return live.id;
  }
  releaseSubtree(liveId, ctx);
  const p: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [],
    activeTabId: null,
  };
  layout.nodes[p.id] = p;
  p.tabs = materializeSide(remoteNode.t, p.id, ctx);
  const bTabs = materializeSide(remoteNode.bt ?? [], p.id, ctx);
  if (bTabs.length > 0) p.bTabs = bTabs;
  // A rebuilt pane has no local view state to preserve: the remote
  // active markers (else the first tab) seed each side.
  p.activeTabId = remoteActiveTabId(remoteNode.t, p.tabs, ctx);
  if (p.bTabs && p.bTabs.length > 0) {
    p.bActiveTabId = remoteActiveTabId(remoteNode.bt ?? [], p.bTabs, ctx);
  }
  applyLeafChrome(remoteNode, p);
  if (remoteNode.f) ctx.remoteFocusPaneId = p.id;
  return p.id;
}

/// Drop a replaced live subtree from the node table, parking any
/// protected tabs the tree-wide match did not place elsewhere.
function releaseSubtree(nodeId: string | null, ctx: ReconcileCtx): void {
  if (!nodeId) return;
  const n = layout.nodes[nodeId];
  if (!n) return;
  if (n.kind === "leaf") {
    for (const t of allPaneTabs(n)) {
      if (!ctx.match.consumed.has(t) && reconcileProtectedTab(t)) {
        ctx.parked.push(t);
        ctx.diverged = true;
      }
    }
  } else {
    releaseSubtree(n.a, ctx);
    releaseSubtree(n.b, ctx);
  }
  delete layout.nodes[nodeId];
}

/// Rebuild a kept leaf's per-side tab lists in remote order, keeping the
/// local active tab whenever its object survived on that side.
function reconcileLeafTabs(
  remoteLeaf: SerLeaf,
  live: LeafNode,
  ctx: ReconcileCtx,
): void {
  const prevA = [...live.tabs];
  const prevB = [...(live.bTabs ?? [])];
  const priorActiveA = live.activeTabId;
  const priorActiveB = live.bActiveTabId ?? null;

  const nextA = materializeSide(remoteLeaf.t, live.id, ctx);
  const nextB = materializeSide(remoteLeaf.bt ?? [], live.id, ctx);
  // Protected tabs of THIS leaf the remote no longer carries stay on
  // their side, after the synced set.
  for (const t of prevA) {
    if (!ctx.match.consumed.has(t) && reconcileProtectedTab(t)) {
      nextA.push(t);
      ctx.diverged = true;
    }
  }
  for (const t of prevB) {
    if (!ctx.match.consumed.has(t) && reconcileProtectedTab(t)) {
      nextB.push(t);
      ctx.diverged = true;
    }
  }
  live.tabs = nextA;
  if (nextB.length > 0) live.bTabs = nextB;
  else if (live.bTabs) live.bTabs = [];

  live.activeTabId = overlayActiveTabId(
    priorActiveA,
    remoteLeaf.t,
    nextA,
    ctx,
  );
  live.bActiveTabId =
    nextB.length > 0
      ? overlayActiveTabId(priorActiveB, remoteLeaf.bt ?? [], nextB, ctx)
      : null;
}

/// Map one side's remote tab list onto live objects: matched tabs move
/// here (terminal titles ride along), unmatched ones are created via the
/// restore constructors. A remote terminal without a `tsid` is skipped --
/// a sync never spawns a PTY -- and flags divergence so the caller pushes
/// back what this window holds, or records an apply of nothing when it holds
/// no layout. Legacy overlay kinds ("s"
/// settings, "h" health) drop silently, as on restore.
function materializeSide(
  sertabs: SerTab[],
  paneId: string,
  ctx: ReconcileCtx,
): Tab[] {
  const out: Tab[] = [];
  for (const sertab of sertabs) {
    const kind = sertab.k ?? "f";
    if (kind === "s" || kind === "h") continue;
    const matched = ctx.match.byRemote.get(sertab);
    if (matched) {
      // Terminal titles are shared structure (a rename should co-view);
      // every other per-tab field on a matched tab stays local.
      if (
        matched.kind === "terminal" &&
        typeof sertab.n === "string" &&
        sertab.n &&
        sertab.n !== matched.title
      ) {
        matched.title = sertab.n;
      }
      ctx.materialized.set(sertab, matched);
      out.push(matched);
      continue;
    }
    if (kind === "t") {
      if (!sertab.tsid) {
        ctx.diverged = true;
        continue;
      }
      const tab = restoreTerminalTabFromSer(sertab);
      ctx.materialized.set(sertab, tab);
      out.push(tab);
      continue;
    }
    const tab =
      kind === "g"
        ? restoreGraphTabFromSer(sertab)
        : kind === "b"
          ? restoreBrowserTabFromSer(sertab)
          : kind === "d"
            ? restoreDashboardTabFromSer(sertab)
            : kind === "x"
              ? restoreExtensionTabFromSer(sertab)
              : kind === "v"
                ? restoreVncTabFromSer(sertab)
                : restoreFileTabFromSer(sertab);
    if (!tab) continue;
    ctx.materialized.set(sertab, tab);
    out.push(tab);
    if (tab.kind === "file" && tab.path) {
      ctx.toLoad.push({ paneId, tabId: tab.id, path: tab.path });
    }
  }
  return out;
}

/// Local active tab wins while it survives on this side; otherwise the
/// remote `a` marker (resolved through the materialized map), then the
/// first tab.
function overlayActiveTabId(
  priorActiveId: string | null,
  sertabs: SerTab[],
  next: Tab[],
  ctx: ReconcileCtx,
): string | null {
  if (priorActiveId && next.some((t) => t.id === priorActiveId)) {
    return priorActiveId;
  }
  return remoteActiveTabId(sertabs, next, ctx);
}

function remoteActiveTabId(
  sertabs: SerTab[],
  next: Tab[],
  ctx: ReconcileCtx,
): string | null {
  const marked = sertabs.find((st) => st.a);
  const mapped = marked ? ctx.materialized.get(marked) : undefined;
  if (mapped && next.some((t) => t.id === mapped.id)) return mapped.id;
  return next[0]?.id ?? null;
}

/// Pane chrome shared by kept and rebuilt leaves: theme override and A/B
/// side visibility. Absent `ht` means "follow global": clear the
/// override rather than keeping a stale local one.
function applyLeafChrome(remoteLeaf: SerLeaf, live: LeafNode): void {
  live.theme =
    remoteLeaf.ht === "d" ? "dark" : remoteLeaf.ht === "l" ? "light" : undefined;
  const side: PaneSide = remoteLeaf.sb ? "b" : "a";
  if (paneSide(live) !== side) {
    live.side = side;
    // Mirror flipHybrid: landing on a side that has tabs but no active
    // id seeds the first tab so the flip shows content.
    const tabs = paneTabs(live, side);
    if (!paneActiveTabId(live, side) && tabs.length > 0) {
      setPaneActiveTabId(live, tabs[0]!.id, side);
    }
  }
}

function serializedLeaves(node: SerNode | null, out: SerLeaf[] = []): SerLeaf[] {
  if (!node) return out;
  if (node.k === "l") {
    out.push(node);
    return out;
  }
  serializedLeaves(node.a, out);
  serializedLeaves(node.b, out);
  return out;
}

/// True when a serialized layout carries durable content -- at least one
/// non-terminal tab (a file/browser/graph/hybrid/dashboard surface).
/// Terminal tabs (`k:"t"`) are ephemeral: the PTY dies on restart and a
/// saved `tsid` only respawns a fresh shell, so a window whose tabs are ALL
/// terminals (or has none) is not worth persisting as a saved window. Used
/// by `serializeSession()` so a terminal-only window deletes its blob
/// instead of saving it.
export function layoutHasDurableContent(layout: SerNode | null): boolean {
  for (const leaf of serializedLeaves(layout)) {
    // Side A plus side B tabs.
    for (const tab of [...leaf.t, ...(leaf.bt ?? [])]) {
      if ((tab.k ?? "f") !== "t") return true;
    }
  }
  return false;
}

/// True when a serialized layout has at least one terminal tab carrying a
/// `tsid` -- i.e. a live server-side PTY to RE-ATTACH on reload. A terminal
/// without a tsid (not yet connected, or its session ended) has nothing to
/// reattach, so persisting a reload snapshot of it would only spawn a stray
/// fresh PTY when restored. Gates the all-terminal reload snapshot in
/// store.svelte.ts so a tsid-less terminal layout is never snapshotted.
export function layoutHasReattachableTerminal(layout: SerNode | null): boolean {
  for (const leaf of serializedLeaves(layout)) {
    for (const tab of [...leaf.t, ...(leaf.bt ?? [])]) {
      if ((tab.k ?? "f") === "t" && !!tab.tsid) return true;
    }
  }
  return false;
}

/// True when a serialized layout is worth persisting for its STRUCTURE alone,
/// even with no durable content and no reattachable PTY: a split (more than one
/// pane, so empty panes survive) or a terminal-only window. Restoring it
/// recreates the panes and spawns FRESH shells for the terminals -- the PTYs are
/// gone after a restart or a workspace off->on, and the layout is what we keep.
/// Gates the on-disk session save (store.svelte.ts) so a terminal-only or
/// empty-split window does not restore blank. A single empty pane stays
/// unpersisted (it is just the default window).
export function layoutHasPersistableStructure(layout: SerNode | null): boolean {
  if (!layout) return false;
  const leaves = serializedLeaves(layout);
  if (leaves.length > 1) return true;
  for (const leaf of leaves) {
    for (const tab of [...leaf.t, ...(leaf.bt ?? [])]) {
      if ((tab.k ?? "f") === "t") return true;
    }
  }
  return false;
}

function firstLeafId(nodeId: string): string {
  const n = layout.nodes[nodeId];
  if (!n) return layout.rootId;
  if (n.kind === "leaf") return n.id;
  return firstLeafId(n.a);
}

/// The Save of `t` a person asks for (`app.file.save`), or a close asks for as one of its steps (`byOp`). The person's Save of a pumped tab strips its trailing whitespace where their setting asks for it (`stripBeforePumpedSave`); a close's never does, since its drain converges the edits the tab already holds and must make none of its own.
export async function saveTab(t: Tab, byOp?: string): Promise<void> {
  if (t.kind !== "file") return;
  if (closeBarrierRefuses({ lifetimes: [t.tabLifetimeId] }, byOp)) return;
  if (byOp === undefined) notePersonWrite(t.tabLifetimeId);
  await performSave(t, byOp, byOp === undefined ? stripBeforePumpedSave : undefined);
}

/// The person's Save of `t` from a gesture nothing awaits (`app.file.save`): a classic write that fails says why on the tab's save line (`sayClassicSaveFailure`), as an autosave's does, and nothing is thrown, since no caller is left to hear it. The write takes a round trip or more, so its failure is said only to the tab whose text it carried: the same life at the path the write went to with no rename followed since, holding the buffer of the same load and of no resolution's answer since (`tabOfFailedIssue`). A tab closed, reopened, moved (back to the same path included), reloaded or given the disk's text meanwhile holds other text than the write carried, and its save line is left as it is.
///
/// A Save asked for while a classic save of the tab's life runs joins that save and fails with it (`performSave`), so the write it is judged by is the running save's pass (`ClassicSaveIssue`), not the tab as the Save found it: a write sent before a reload fails over the old load's text, whoever asked last.
export async function saveTabByPerson(t: FileTab): Promise<void> {
  const own = classicSaveIssue(t);
  const saving = saveTab(t);
  // The classic save of the tab's life that runs once this Save has started or joined it: `saveTab` reaches `performSave` in the call's own turn. A Save a pump takes may read here a save still running for an earlier load, whose identity the tab no longer holds; nothing is said to a pumped tab anyway (`sayClassicSaveFailure`).
  const issue = classicSaveIssues.get(t.tabLifetimeId) ?? own;
  try {
    await saving;
  } catch (e) {
    const live = tabOfFailedIssue(t, issue);
    if (live !== null) sayClassicSaveFailure(live, e);
  }
}

/// The tab of `t`'s life whose save line a failure of the classic save's pass `issue` is said on: one that stands where the pass found it (`tabOfIssue`), holding the buffer of the same load and of no resolution's answer since. A tab reloaded or given the disk's text meanwhile holds other text than the write carried.
function tabOfFailedIssue(t: FileTab, issue: ClassicSaveIssue): FileTab | null {
  const live = tabOfIssue(t, issue);
  if (live === null) return null;
  if (tabInstalledLoads.get(live.id) !== issue.installed || tabBufferReplacements.get(live.id) !== issue.replaced) return null;
  return live;
}

/// The strip of trailing whitespace a person's Save of a pumped tab makes where their setting asks for it, run by the pump's delegate in the turn the pump takes the Save (`DocSaveDelegate`): one edit of the person's that the Save's own exchange carries and flushes. Made any earlier, the pump's own push would send it ahead of the Save, which could then only learn whether it landed.
///
/// It strips only while the tab of `t`'s life takes the person's edits as its pump's: loaded, not read only, not shown missing its file, with no close holding its writes, and a pump that has not stopped, found the file gone or left it unchecked, and asks no question. Anywhere else the strip would be an edit the pump may never send, one that answers the question unasked, or one a reload that is reading or a close that holds the tab would meet as the person's unconfirmed edit; the Save goes on without it, as it does where the strip is refused over a live preedit.
function stripBeforePumpedSave(t: FileTab): void {
  untrack(() => {
    if (!editorToolsPrefs.stripTrailingWhitespaceOnSave) return;
    const live = tabOfLife(t);
    if (live === null || live.loading || tabSendsNothing(live) || live.fileMissing !== null || closeRefusesWrite(live)) return;
    const reading = replicaReadingOf(live);
    if (reading === null || reading.stop !== null || reading.missing || reading.unchecked) return;
    if (hubFor(live.id)?.replica().question !== null) return;
    stripTabTrailingWhitespace(live);
  });
}

/// End the missing state of a tab a move of the page's took to the path its
/// file went to, at the move's answer: a word that the file went, heard from
/// the path it left while the move was on its way, is not of the file the
/// tab went with. A load's error stays: a tab whose read failed holds none of
/// the file, and reads as failed until a load gives it the file's text.
/// No-op if no tab matches.
///
/// The page's own move marks nothing missing while it is on its way
/// (`leavesByOwnMove`), so a tab still missing its file at the answer was
/// missing it before the move, and the file the move brought is another
/// program's. Where the tab holds text that may be its only copy, that text
/// is kept unsaved, as a load that finds a file back under it keeps it
/// (`fileBackUnderText`): a save meets the file as the write conflict, a
/// session that takes the tab asks, and a close asks.
///
/// A tab with no buffer of its own (`holdsOwnBuffer`) stays missing, as one whose read failed stays failed: it holds none of the file the move brought, and without the state it would show an empty editor for a file nothing read. Its Re-open reads the file where the tab now is.
///
/// A tab a pump holds stays missing too, whatever its pump or a Save here of it says. Its text is its pump's, which takes nothing from the file the move brought, and that pump stops once the tab has left the path it was bound to, so only a load takes the tab to the file: the missing state is what offers Save here, Find and Close until one does. The state names the path the tab is now at, which is where its Save here writes. The classic unsaved mark says nothing of a pump's text and is never set on such a tab.
export function clearMovedTabMissing(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found?.tab.fileMissing) return;
  const t = found.tab;
  if (!holdsOwnBuffer(t)) return;
  if (replicaReadingOf(t) !== null) {
    found.tab.fileMissing.path = t.path;
    return;
  }
  const onlyCopy = holdsOnlyCopyText(t);
  t.fileMissing = null;
  if (onlyCopy) withholdLiveSave(t, MOVED_UNDER_TEXT_REASON);
}

/// What the save line says of a tab missing its file that a move took to the
/// file it brought.
const MOVED_UNDER_TEXT_REASON = "the file the move brought here may hold other text; a save meets it as a conflict";

export function markTabFileMissing(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found) return;
  markFileMissing(found.tab);
  // A workspace's draft did not move to another path of the workspace, so
  // no file of the workspace is suggested in its place.
  if (isDraftClientPath(found.tab.path)) return;
  void runSuggestReopenLookup(tabId, found.tab.path, found.tab.tabLifetimeId, missingMarks.get(tabId) ?? 0);
}

/// Mark as missing every open tab on a draft whose lifetime the drafts list
/// no longer has: the draft was discarded or saved to the workspace, here or
/// in another window. Runs after each answered list.
function markGoneDraftTabs(): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind !== "file" || t.fileMissing || !draftGone(t.path)) continue;
      markFileMissing(t);
    }
  }
}
onDraftsListed(markGoneDraftTabs);

/// Whether a tab is open on a workspace's draft.
export function hasWorkspaceDraftTab(): boolean {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "file" && isDraftClientPath(t.path)) return true;
    }
  }
  return false;
}

/// A draft was saved to the workspace, here or in another window: each tab
/// on its primary follows the file to `destination`. A tab already marked
/// missing follows too and loses the mark, since the list and the news of
/// the promotion arrive in either order. A clean buffer is read again from
/// the new path. One that holds unsaved text, loading or not, is kept as
/// typed, and its next save meets the file that is there now
/// (`reloadPromotedDraftTab`).
export function followPromotedDraft(source: string, destination: string): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind !== "file" || t.path !== source) continue;
      void reloadPromotedDraftTab(t, destination);
    }
  }
}

/// Debounced watcher-event reaction for "Removed" / "Renamed"
/// frames on an open file's path. Atomic-write patterns (temp +
/// rename) make the file vanish for a few milliseconds before
/// reappearing under the same name; chan's own self-write
/// dedupe usually suppresses the echo but races still leak
/// through, and external editors that don't go through
/// chan-server bypass the dedupe entirely. Delay the missing-
/// check long enough for the path to come back if it's going
/// to, then resolve via a path stat.
///
/// The wait holds its check (`FileCheck`), the one its end reads for: where a later check of the tab begins (`nextFileCheckGeneration`) or the check is answered (`fileCheckAnswered`), it ends unread.
const pendingMissingChecks = new Map<string, { check: FileCheck; timer: ReturnType<typeof setTimeout> }>();
const MISSING_CHECK_DEBOUNCE_MS = 150;

/// A check of a tab's file whose read said nothing of the file (no answer
/// within the load's bound, a transport error, a refusal other than 404) is
/// asked again, by tab id, after a wait that doubles from the first to the
/// last: the word that started it (the watcher's removal, a refused attach,
/// a move's end) has no other check behind it, and a tab whose file is gone
/// would read saved over no file. A read that answers ends it, and so does
/// the watcher's word that the file is back (`cancelMissingFileCheck`).
///
/// A word heard afresh that begins a later check of the tab ends the wait too, with the count of the waits it had (`scheduleMissingFileCheck`, `checkFileIsThere`): the later check's first wait is the first one, whether it waits out a read that said nothing or a load of the tab that is reading. Each later wait of the same check is twice the last, one that met a load reading included (`askFileRoute`).
const fileCheckRetries = new Map<string, { timer: ReturnType<typeof setTimeout> | null; attempts: number }>();
const FILE_CHECK_RETRY_FIRST_MS = 1_000;
const FILE_CHECK_RETRY_MAX_MS = 30_000;

/// The tabs a check of whether their file is there has asked about and no
/// read has answered for yet, by id: from the watcher's word that the file
/// was removed (`scheduleMissingFileCheck`), a refused attach's or a move's
/// end's question (`checkFileIsThere`), through each read that said nothing
/// of the file and the wait before it is asked again (`fileCheckRetries`),
/// until a read answers, the watcher says the file is back, or the tab left
/// the path (`fileCheckAnswered`). The file may be gone meanwhile, so the
/// tab may hold the only copy of its text (`holdsUncheckedFileText`). It is
/// reactive, as `removalsHeard` is: a tab's host keeps its recovery record
/// while that holds, from the moment the check is asked.
const fileChecksUnanswered = new SvelteSet<string>();

function askFileCheckAgain(tabId: string, check: () => void): void {
  fileChecksUnanswered.add(tabId);
  const prior = fileCheckRetries.get(tabId);
  if (prior?.timer) clearTimeout(prior.timer);
  const attempts = (prior?.attempts ?? 0) + 1;
  const entry: { timer: ReturnType<typeof setTimeout> | null; attempts: number } = { timer: null, attempts };
  entry.timer = setTimeout(() => {
    entry.timer = null;
    check();
  }, Math.min(FILE_CHECK_RETRY_FIRST_MS * 2 ** (attempts - 1), FILE_CHECK_RETRY_MAX_MS));
  fileCheckRetries.set(tabId, entry);
}

/// Ends the tab's wait to ask a check of its file again (`fileCheckRetries`), with the count of the waits it had: the next wait is the first one.
function endAskAgainWait(tabId: string): void {
  const prior = fileCheckRetries.get(tabId);
  if (prior?.timer) clearTimeout(prior.timer);
  fileCheckRetries.delete(tabId);
}

/// Ends the wait of the watcher's word that the tab's file was removed (`pendingMissingChecks`), where one is armed: its check reads nothing.
function endRemovalWait(tabId: string): void {
  const pending = pendingMissingChecks.get(tabId);
  if (pending === undefined) return;
  clearTimeout(pending.timer);
  pendingMissingChecks.delete(tabId);
}

/// The tab's latest check of its file is answered: nothing of it waits on, its wait to ask again and the wait of the watcher's word included.
function fileCheckAnswered(tabId: string): void {
  endAskAgainWait(tabId);
  // The word's wait was the check's, and a word answered reads nothing.
  endRemovalWait(tabId);
  fileChecksUnanswered.delete(tabId);
  fileCheckGenerations.delete(tabId);
  watcherFileChecks.delete(tabId);
  // The holder a board's refused attach named is kept only while its check stands.
  boardFileChecks.delete(tabId);
  boardCheckReplacements.delete(tabId);
}

/// The generation of each tab's latest check at the files route (`FileCheck`), by tab id: set as such a check begins (`beginFileCheck`), as a move's end or a refused attach asks (`checkFileIsThere`) or the watcher says the file was removed (`scheduleMissingFileCheck`), and gone once any check of the tab is answered (`fileCheckAnswered`), the watcher's word that the file is back included. A check whose generation is no longer here was answered or taken over by a later one: what it hears touches nothing of the tab's, not the record of checks unanswered, not the wait before asking again, not the missing mark, and its word's wait before it reads ends with it.
const fileCheckGenerations = new Map<string, number>();
let fileChecksBegun = 0;

/// The generation of the latest check of each tab's file that the watcher's word began (`scheduleMissingFileCheck`), by tab id: set as the word's wait is armed (`armMissingFileCheck`), which every such check is as it begins. The tab's latest check is the watcher's while its generation (`fileCheckGenerations`) is the one here. A check a move's end or a refused attach asked (`checkFileIsThere`) is never armed, and is not the watcher's.
const watcherFileChecks = new Map<string, number>();

/// The watcher's removals heard while a live session held the tab, by tab
/// id: the path each named. The session speaks for the path while the page
/// can hear it, so the check waits. It is not dropped: a session that ends
/// or loses its channel with no word of the file leaves nobody else to say
/// the file is gone, and the tab would read saved over no file.
const removalsHeard = new SvelteMap<string, string>();

/// A tab's session changed state with a removal heard for the tab. One the
/// server has answered since speaks for the path (its `removed`, its disk
/// conflict, or a snapshot of the file that is there), and so does a tab
/// already marked missing: the removal is forgotten. A session that no
/// longer holds the tab (stopped, released, or past its reconnect grace)
/// leaves the check to the files route, as for a tab with no session.
///
/// A session that answered (`answered`, its attachment) also speaks past the watcher's check of the tab begun before it, whichever step that check is at: the word's wait, the commit of the editor's input, its read or reload, a wait for a load or to ask again. That check ends here (`fileCheckAnswered`), so nothing it hears later hands its word to the session (`wordPassesToLiveWriter`), which no second attachment would settle, or marks the tab missing, even once the session has let go. A check a move's end or a refused attach asked (`checkFileIsThere`) stands: it asks the files route of the tab's path, hands nothing to a session and ends as its own read answers, and a refused attach's session dials no more.
///
/// The checks and the removals are kept by tab id, and settle on the layout's object for the id (a move replaces the object and keeps the life). An attachment settles them only for a session of the life the layout holds under that id: a session of a closed life, lingering in its release or answering a push, answers nothing of a tab reopened under the id and ends none of its checks. Any other change of state, a closed life's end included, hands a removal kept on the id to whichever tab holds the id now: a tab marked missing forgets it; a tab whose own session holds it keeps it for that session; any other tab is handed it as the watcher's word (`scheduleMissingFileCheck`), which a pump that holds the tab takes for its own check, a tab that has left the path drops, and otherwise begins the tab's check of the path, holding its text unchecked until its read answers. With no tab holding the id, a change of state forgets the removal only at the session's end (`setTabDocState` clears the tab's state before it asks) and keeps it on the id before then, so a tab reopened under the id meanwhile is handed it at the session's next change of state other than an attachment, its end at the latest. So a removal a closed life heard outlasts every tab of the id only until that life's session ends, and leaves no tab reopened under the id unchecked with nothing to answer it.
function settleRemovalHeard(asked: FileTab, answered: boolean): void {
  const t = liveFileTabById(asked.id);
  if (t === null) {
    if (!answered && asked.doc === undefined) removalsHeard.delete(asked.id);
    return;
  }
  if (answered && t.tabLifetimeId !== asked.tabLifetimeId) return;
  if (answered) {
    if (watcherFileChecks.get(t.id) === fileCheckGenerations.get(t.id)) fileCheckAnswered(t.id);
    removalsHeard.delete(t.id);
    return;
  }
  const path = removalsHeard.get(t.id);
  if (path === undefined) return;
  if (t.fileMissing) {
    removalsHeard.delete(t.id);
    return;
  }
  if (isDocAttached(t)) return;
  removalsHeard.delete(t.id);
  scheduleMissingFileCheck(t.id, path);
}

/// Test seam: forget every check of a tab's file and every removal held for
/// a session, as a page that starts afresh has none. A test that ends with a
/// check's wait pending under fake timers drops the wait's timer, and its
/// tab's id, reused by the next test, would read as one a check has not
/// answered for.
export function forgetFileChecksForTests(): void {
  for (const entry of fileCheckRetries.values()) if (entry.timer) clearTimeout(entry.timer);
  fileCheckRetries.clear();
  for (const { timer } of pendingMissingChecks.values()) clearTimeout(timer);
  pendingMissingChecks.clear();
  fileChecksUnanswered.clear();
  fileCheckGenerations.clear();
  watcherFileChecks.clear();
  removalsHeard.clear();
  pathHeldChecks.clear();
  boardFileChecks.clear();
  boardCheckReplacements.clear();
  boardTakes.clear();
}

/// The watcher's word that the file of the tab of `tabId` at `path` was removed, heard afresh. A pump or a live session that holds the tab speaks for its path, and the word passes to it (`wordPassesToLiveWriter`), with the tab's check of that path under way, as a check asked again passes it (`askMissingFileCheckAgain`). A word of a path the tab has left names nothing of the tab's checks, and begins none. Otherwise the word begins the tab's latest check (`beginFileCheck`), of the tab as it stands now, and every step of that check carries it unchanged: the wait before it reads (`armMissingFileCheck`), its read or reload (`resolveMissingFileCheck`), and each wait to ask again (`askMissingFileCheckAgain`). It takes over from a check of the tab that waits to ask again: that wait ends, so a failed read of the new check waits the first wait.
export function scheduleMissingFileCheck(tabId: string, path: string): void {
  const t = liveFileTabById(tabId);
  if (t === null) return;
  if (wordPassesToLiveWriter(t, path)) {
    // The pump's own check, or the session that keeps the word (`removalsHeard`), speaks for the file the tab is at from here: a check of it still under way would ask again past the session's answer, and keep the tab's text unchecked after it.
    if (t.path === path) fileCheckAnswered(tabId);
    return;
  }
  // The tab's latest check is of the path it is at.
  if (t.path !== path) return;
  endAskAgainWait(tabId);
  armMissingFileCheck(beginFileCheck(t));
}

/// Whether a pump or a live session that holds `t` speaks for its path, and takes the watcher's word that the file at `path` was removed in place of a check at the files route. A pump starts its own check of the file. A session's `removed` frame routes into the missing-file machinery directly, so a watcher-driven probe would double-fire and race the reconciler's rename handling: the word is kept for the session's end (`settleRemovalHeard`), and the tab's text counts as unchecked meanwhile (`holdsUncheckedFileText`).
function wordPassesToLiveWriter(t: FileTab, path: string): boolean {
  // A pump speaks for its tab's path from its load to the tab's next load: nothing the watcher says replaces or reloads a pumped load.
  if (pumpedLoad(t)) {
    pumpFor(t.id)?.absenceHint();
    return true;
  }
  if (isDocAttached(t)) {
    removalsHeard.set(t.id, path);
    return true;
  }
  return false;
}

/// Starts the wait before the watcher's check `check` reads (`resolveMissingFileCheck`), as the word is heard afresh (`scheduleMissingFileCheck`) or again, once the check's wait to ask again ran out (`askMissingFileCheckAgain`). The wait holds the check itself, so its end reads for the tab as the word found it, never for whichever tab holds the id and path by then, and a word heard again goes on with its check's waits, each twice the last.
function armMissingFileCheck(check: FileCheck): void {
  watcherFileChecks.set(check.tabId, check.generation);
  fileChecksUnanswered.add(check.tabId);
  const timer = setTimeout(() => {
    pendingMissingChecks.delete(check.tabId);
    void resolveMissingFileCheck(check);
  }, MISSING_CHECK_DEBOUNCE_MS);
  pendingMissingChecks.set(check.tabId, { check, timer });
}

/// Cancel any pending missing-file check for `tabId`. Called
/// when a subsequent watcher frame (e.g. a "Created" that
/// follows a temp + rename "Removed") confirms the file is
/// back; the check would resolve the same way but cancelling
/// avoids the extra read.
export function cancelMissingFileCheck(tabId: string): void {
  removalsHeard.delete(tabId);
  fileCheckAnswered(tabId);
}

/// The paths, files and folders, that a move this page asked for is taking
/// away, each with the number of such moves: from the request's send
/// (`issueOwnMove`) until its end (`endOwnMove`), once the page has followed
/// its answer or heard that it was refused or failed.
///
/// chan-server writes the sessions at a move's sources, renames, and then has
/// each of those sessions let its file go and say `removed` on the path the
/// file left, before it answers the move; a push it reads after that write is
/// refused as `removed`, and an attach that waited for the move finds no file.
/// The page that asked for the move hears those words first, and they are not
/// of a file that went: the file is where the move put it, and the answer
/// takes the tab there. So while a tab's path is leaving by such a move,
/// nothing marks the tab missing, drops what it names or withholds its save
/// on those words (`leavesByOwnMove`). A move that ends without taking the
/// tab (refused, failed, or answered where the page could not hear it) has
/// each such word asked for again, of the server as it is then. The watcher's
/// frames for those paths are dropped meanwhile too, by the file browser, so
/// a tab no live session holds, left at such a path, is asked about at the
/// files route then (`checkFileIsThere`): a move that got no answer may have
/// taken its file.
const ownMovesOut = new Map<string, number>();

/// Counts the changes of `ownMovesOut`, for what shows whether a path is leaving (`pathLeavesByOwnMove`): it hears a move's start and its end alike.
let ownMovesChanged = $state(0);

/// An open tab at or under a source of a move this page asked for, as the move captured it in the turn its request was sent (`issueOwnMove`). The move acts on that tab only through its entry, and only while the tab still stands as captured (`entryTab`): a tab opened, reloaded or replaced under the same id after the send is not one the request was about, and nothing the move does reaches it.
interface OwnMoveEntry {
  /// The source of the request the tab is at or under: the answer's mapping of that source is the tab's.
  readonly source: string;
  readonly tabId: string;
  readonly lifetime: string;
  readonly path: string;
  readonly renames: number;
  /// The tab's load counter at the send (`tabLoadVersions`).
  readonly loads: number | undefined;
  /// Whether that load was still reading at the send: what it binds or installs is the tab's as captured.
  readonly reading: boolean;
  /// What held the tab's text: a pumped tab's pump binding and hub, none for a classic tab.
  binding: PumpBinding | null;
  hub: Mirror | undefined;
  /// What held a drawing's board (`LiveSessionKind.moveHandle`): its session or none, and its client id; null for any other tab.
  board: BoardMoveHandle | null;
  /// The answer had the drawing's board look its file up (`hintBoardEntry`): that lookup, not the files route, says at the release whether the file is gone.
  lookedUp?: boolean;
  /// The request has ended without mapping the tab.
  ended: boolean;
  /// The answer leaves the tab's file where the tab is: nothing moved for the tab's source (a no-op, a skip, or a refusal before any rename), or the tab's pump has already followed the move the answer names and stands where that follow proved the document (`ReplicaPump.followed`). Its release asks nothing of the tab's file but what was put off while the move was out.
  unmoved: boolean;
}

/// A move this page asked for, from its send (`issueOwnMove`) to its end (`endOwnMove`).
export interface OwnMove {
  readonly sources: readonly string[];
  /// The tabs the move captured at its send that no mapping of its answer has taken yet.
  readonly entries: Set<OwnMoveEntry>;
}

/// The entries no mapping has taken and no release has ended, of the moves this page asked for that are out and of those that ended without mapping them. An ended move's entry waits here until no such move takes its path away (`releaseEntries`).
const heldEntries = new Set<OwnMoveEntry>();

/// The loads that found no file at a path a move this page asked for was taking away, each one such a move captured (`cutByOwnMove`), by tab id: the lifetime and the load counter of each. Each is read again at the path the move's answer takes its tab to (`rekeyEntry`), or taken up at the path it is left at once its entry is released (`releaseEntries`).
const loadsCutByOwnMove = new Map<string, { lifetime: string; loads: number }>();

/// The moves sent through `ownMoveIsOut`, which names a move by its sources alone, oldest first.
const movesBySources: OwnMove[] = [];

/// The send of a move this page asked for of `sources`, called in the turn its request goes out: from here its sources are leaving (`leavesByOwnMove`), and each open tab at or under one of them is captured as it stands now. Only those tabs follow the move's answer (`answerOwnMove`) or are asked about at its end (`endOwnMove`). The pump of each is told in this turn, so its absence check acts on nothing it heard before the send (`ReplicaPump.ownMoveOut`).
export function issueOwnMove(sources: readonly string[]): OwnMove {
  countOwnMove(sources, true);
  const move: OwnMove = { sources: [...sources], entries: captureEntries(sources) };
  for (const e of move.entries) heldEntries.add(e);
  // Told once every entry is held, so a check the word ends finds the move taking its address away.
  for (const e of move.entries) pumpFor(e.tabId)?.ownMoveOut();
  return move;
}

/// The answer of `move` says `evidence` of its source `from`, and each tab the move captured at or under `from` that still stands as captured (`entryTab`) acts on it; no other tab does, one at `from` or at the destination now included. A tab no pump holds takes the mapping of an item that moved, whatever the server recorded of it (`mapEntry`). A pumped tab takes a mapping only where the item moved with no intent recorded (`legacy`), the one case its pump has nothing to follow; otherwise the answer is only a word for its pump to look up at the path it dialed (`moveHint`), provisional for an item with an intent and none where the answer cannot say, since an answer never proves where a document's history went. An item whose intent the pump's follow already took is no word at all: that follow ended where an answer proved the document, back at the tab's path where the tab still stands as captured, and a lookup now would follow the move a second time. A drawing whose board opts in to move frames takes the board's own arm (`answerBoardEntry`). A tab left at its path is released at the move's end: one the answer said nothing moved for, or whose pump followed the move already, asks nothing then but what it put off (`releaseEntries`). A pump stopped because a move could not be verified, or a board stopped for its life, takes nothing from any answer.
export function answerOwnMove(move: OwnMove, from: string, evidence: SourceEvidence): void {
  for (const e of [...move.entries]) {
    if (e.source !== from) continue;
    const t = entryTab(e);
    if (t === null || stoppedUnverified(t)) {
      move.entries.delete(e);
      heldEntries.delete(e);
      continue;
    }
    if (e.board?.opted === true) {
      answerBoardEntry(move, e, from, evidence);
      continue;
    }
    const pumped = pumpedLoad(t);
    switch (evidence.kind) {
      case "legacy":
        mapEntry(move, e, mappedPath(e.path, from, evidence.to));
        break;
      case "durable":
      case "older":
        if (!pumped) mapEntry(move, e, mappedPath(e.path, from, evidence.to));
        else if (evidence.kind === "durable" && pumpFor(t.id)?.followed(evidence.intent) === true) e.unmoved = true;
        else hintEntry(e, t, evidence.kind === "durable" ? "provisional" : "none");
        break;
      case "unknown":
        if (pumped) hintEntry(e, t, "none");
        break;
      case "unmoved":
        e.unmoved = true;
        break;
    }
  }
}

/// The answer of `move` says `evidence` of the source `from` of the opted-in board `e` captured. An item that moved with no intent recorded takes the legacy rekey, which keeps the board's id: the session the board takes at the new path resumes it there (`LiveSessionKind.boardRekeyed`). Any other word that the item may have moved, a durable intent, an older server's 200 or an answer the page cannot stand on, has the board look its file up at the path it is at, with its id, provisionally for a durable item (`LiveSessionKind.moveHinted`), and its entry is held for its release. An older server's answer names no items and binds no id; the page cannot tell which server gave an answer it cannot stand on, which may have bound it. Nothing moved leaves the board where it is.
function answerBoardEntry(move: OwnMove, e: OwnMoveEntry, from: string, evidence: SourceEvidence): void {
  switch (evidence.kind) {
    case "legacy":
      for (const rekeyed of boardRekeyHooks) rekeyed(e.tabId, e.board!);
      mapEntry(move, e, mappedPath(e.path, from, evidence.to));
      return;
    case "durable":
      hintBoardEntry(e, "provisional", true);
      return;
    case "older":
      hintBoardEntry(e, "none", false);
      return;
    case "unknown":
      hintBoardEntry(e, "none", true);
      return;
    case "unmoved":
      e.unmoved = true;
      return;
  }
}

/// The board `e` captured looks its file up at the path it is at, with `evidence` the answer's word of the move and `binds` whether the server that answered may hold the board's id bound (`LiveSessionKind.moveHinted`). Where that lookup runs, the entry is marked: its release leaves the file's absence to the lookup (`releaseEntries`).
function hintBoardEntry(e: OwnMoveEntry, evidence: "provisional" | "none", binds: boolean): void {
  for (const hinted of moveHintHooks) if (hinted(e.tabId, e.board!, evidence, binds)) e.lookedUp = true;
}

/// The tab `e` captured moves where the answer of `move` took its item, and a word that its file went, heard from the path it left while the move was out, ends in that turn (`clearMovedTabMissing`).
function mapEntry(move: OwnMove, e: OwnMoveEntry, to: string): void {
  move.entries.delete(e);
  heldEntries.delete(e);
  if (!rekeyEntry(e, to)) return;
  clearMovedTabMissing(e.tabId);
  // A classic write the move held is written at the path the tab is at now, where no move of the page's takes it away.
  rearmWritesHeldByOwnMove();
}

/// Whether the board of `t`'s life stopped for that life (`LiveSessionKind.boardStopped`): the server could not bind its id, or nothing proved where its file went. The stop keeps the board's claims, the tab's unsaved mark and the stop's line until the person's own Reload, which installs the file's text they chose, or a reopen; no automatic answer ends it.
function boardStopStands(t: FileTab): boolean {
  return boardStopQueries.some((stopped) => stopped(t.id, t.tabLifetimeId));
}

/// The pump of `t`, the tab `e` captured, hears the answer's word of its move and looks the document up at the path it dialed: a follow speaks for the tab from here, so a load the move cut short is its to take up, never a read at either path. The tab stays at its path and its entry is released at the move's end, when a pump that does not follow (one with no epoch to look up, which a word of nothing leaves as it was) is checked as any other.
function hintEntry(e: OwnMoveEntry, t: FileTab, evidence: "provisional" | "none"): void {
  takeCut(e);
  pumpFor(t.id)?.moveHint(evidence);
}

/// Whether the pump of `t`'s life stopped because a move could not be verified, or its board stopped for the life (`boardStopStands`): nothing proved where its document went, the text is only the tab's, and no later word, an answer of the page's own move included, takes the tab anywhere.
function stoppedUnverified(t: FileTab): boolean {
  if (boardStopStands(t)) return true;
  const reading = untrack(() => replicaReadingOf(t));
  return reading?.stop === "moved" && reading.unverified === true;
}

/// The end of `move`: its answer followed, or its refusal or failure heard. A source no other move this page asked for still takes away is no longer leaving, and the live-session kinds are told. A word that a tab's file went, put off by path while that path was leaving (`ownMoveDefers`), is asked again for a tab no such move captured (`askPathHeldAgain`). Each tab the move captured that its answer did not map is released once no such move takes its path away (`releaseEntries`), and a pump's check put off while such a move was out runs then, whatever became of its tab's entry (`resumeChecksPutOff`). A classic write held while the path was leaving is written then, at the path the tab is at (`rearmWritesHeldByOwnMove`).
export function endOwnMove(move: OwnMove): void {
  countOwnMove(move.sources, false);
  for (const source of move.sources) {
    if (ownMovesOut.has(source)) continue;
    for (const hook of ownMoveEndedHooks) hook(source);
  }
  for (const e of move.entries) e.ended = true;
  move.entries.clear();
  askPathHeldAgain();
  releaseEntries();
  resumeChecksPutOff();
  rearmWritesHeldByOwnMove();
}

/// A move this page asked for of `sources` is sent (`out`), or has ended: the send and the end (`issueOwnMove`, `endOwnMove`) for a caller that names a move by its sources alone and maps none of them. An end ends the oldest move sent here with the same sources.
export function ownMoveIsOut(sources: readonly string[], out: boolean): void {
  if (out) {
    movesBySources.push(issueOwnMove(sources));
    return;
  }
  const at = movesBySources.findIndex((m) => m.sources.length === sources.length && m.sources.every((s, i) => s === sources[i]));
  endOwnMove(at < 0 ? { sources, entries: new Set() } : movesBySources.splice(at, 1)[0]!);
}

function countOwnMove(sources: readonly string[], out: boolean): void {
  for (const source of sources) {
    const n = (ownMovesOut.get(source) ?? 0) + (out ? 1 : -1);
    if (n > 0) ownMovesOut.set(source, n);
    else ownMovesOut.delete(source);
  }
  ownMovesChanged = untrack(() => ownMovesChanged) + 1;
}

/// An entry for each open tab at or under one of `sources`, as the tab stands now, under the first source that holds it.
function captureEntries(sources: readonly string[]): Set<OwnMoveEntry> {
  const entries = new Set<OwnMoveEntry>();
  for (const t of untrack(openFileTabs)) {
    const source = sources.find((s) => isAtOrUnder(t.path, s));
    if (source === undefined) continue;
    entries.add({
      source, tabId: t.id, lifetime: t.tabLifetimeId, path: t.path, renames: renamesFollowed(t.id),
      loads: tabLoadVersions.get(t.id), reading: tabLoadControllers.has(t.id),
      binding: pumpBindingOf(t), hub: untrack(() => hubFor(t.id)), board: boardHandleOf(t.id), ended: false, unmoved: false,
    });
  }
  return entries;
}

/// Where a move of `from` to `to` puts `path`, at or under `from`.
function mappedPath(path: string, from: string, to: string): string {
  return path === from ? to : `${to}${path.slice(from.length)}`;
}

/// The tab `e` captured, where it still stands as captured: the tab of that id and life, at the same path with the same renames followed, under the same load, held by the same pump and hub or by none, and a drawing's board by the same session or none, with the same client id (`sameBoard`). The load that was reading at the send may have bound a pump and hub since (its binding's version is its counter), installed classic text, or led its board to take a session: what it left is the tab as captured from then on, and a board adopts only the first session the life took under that load (`BoardMoveHandle.ofLoad`). Any other change (a load begun since, a replacement under the same id, a rename followed, another pump, a board that took a session after the send or left the one it had, a session taken after the load's own, as after a switch to Source and back) leaves null, and the move does nothing for that tab.
function entryTab(e: OwnMoveEntry): FileTab | null {
  const t = liveFileTabById(e.tabId);
  if (t === null || t.tabLifetimeId !== e.lifetime || t.path !== e.path || renamesFollowed(t.id) !== e.renames ||
    tabLoadVersions.get(t.id) !== e.loads) return null;
  const binding = pumpBindingOf(t);
  const hub = untrack(() => hubFor(t.id));
  const board = boardHandleOf(t.id);
  if (binding === e.binding && hub === e.hub && sameBoard(board, e.board)) {
    e.board = board;
    return t;
  }
  if (!e.reading || (binding !== null && binding.version !== e.loads)) return null;
  if (!sameBoard(board, e.board) && e.board?.session != null) return null;
  if (!sameBoard(board, e.board) && board?.ofLoad === false) return null;
  e.binding = binding;
  e.hub = hub;
  e.board = board;
  return t;
}

/// Releases each entry whose move has ended without mapping its tab, once no move this page asked for takes its path away (`leavesByOwnMove`), whether or not that move captured the tab: one sent before the tab opened takes the file away all the same. A tab that still stands as captured (`entryTab`) takes up what it put off while the path was leaving, once. A load the move cut short, on a tab that still holds no buffer of its own, is read again at the path the tab names, as a first open reads it: a file put back there is installed, and one not there reads as missing. The check of the file the other tabs take would find a file there and read nothing, leaving an empty editor. A tab that holds a buffer keeps it and has its file asked about: a pump checks its own, and a tab with no live session is asked about at the files route (`checkFileIsThere`), since a move with no answer may have taken its file. A drawing whose board the answer had look its file up (`hintBoardEntry`) leaves that to the board while the board still asks (`LiveSessionKind.entryReleased`): its lookup speaks for the file, and a read now would ask a second time and mark the tab missing under it. One whose lookup ended with nothing left to ask again, as a session stopped for good after a word it held, is asked about at the files route. Where the answer said nothing moved for the tab, its file is where it was, and only a word put off while the move was out is asked again: a cut load, a check a word started (`ownMoveDefers`), or a pump's check waiting for the move's end.
function releaseEntries(): void {
  for (const e of [...heldEntries]) {
    if (!e.ended || leavesByOwnMove(e.path)) continue;
    heldEntries.delete(e);
    const t = entryTab(e);
    if (t === null) continue;
    let boardAsks = false;
    if (e.board !== null) for (const released of entryReleasedHooks) if (released(t.id, e.board)) boardAsks = true;
    const cut = takeCut(e);
    const putOff = takePutOff(e) || (pumpedLoad(t) && untrack(() => replicaReadingOf(t))?.checking === true);
    if (cut && !holdsOwnBuffer(t)) {
      t.fileMissing = null;
      t.loading = true;
      void loadTabContent(t.id, t.path);
    } else if (e.unmoved && !cut && !putOff) continue;
    else if (pumpedLoad(t)) pumpFor(t.id)?.absenceHint();
    else if (!isDocAttached(t) && !(e.lookedUp === true && boardAsks)) checkFileIsThere(t.id, t.path);
  }
}

/// Takes up the absence check of each bound pump at whose address no move this page asked for is taking the path away any more: a check that such a move put off (`PumpHost.leaving`) waits for this. The tab's entry takes up its own pump's check at its release (`releaseEntries`), but a load begun after the send drops that entry (`entryTab`) even where it ends installing nothing, as a Reload whose read failed does, and leaves the same pump speaking for the file with its check still put off. Each pump is asked as `absenceHint` asks it, and only one whose check is under way: a check put off runs, one already asking goes on as it was, and nothing of any entry, its mapping included, is applied.
function resumeChecksPutOff(): void {
  for (const { binding, pump } of boundPumps()) {
    if (leavesByOwnMove(binding.address().path) || pump.reading().checking !== true) continue;
    pump.absenceHint();
  }
}

/// The words that a tab's file went, put off because a move this page asked for was taking the tab's path away (`ownMoveDefers`), by tab id: the tab's life and the path the word was of. Each is asked again once no such move takes that path away (`askPathHeldAgain`).
const pathHeldChecks = new Map<string, { lifetime: string; path: string }>();

/// Whether a word that the file of the tab of `tabId` at `path` went waits for the end of a move this page asked for that is taking `path` away (`leavesByOwnMove`), whose own rename leaves no file there. The word is recorded to be asked again at that end, whether or not the move captured the tab: one opened after the send waits on the path all the same.
function ownMoveDefers(tabId: string, path: string): boolean {
  if (!leavesByOwnMove(path)) return false;
  const t = liveFileTabById(tabId);
  if (t !== null) pathHeldChecks.set(tabId, { lifetime: t.tabLifetimeId, path });
  return true;
}

/// The classic writes a move this page asked for held (`ownMoveHoldsWrite`): the id of each held tab, by its life. Each is written again once no such move takes the tab's path away (`rearmWritesHeldByOwnMove`).
const writesHeldByOwnMove = new Map<string, string>();

/// Whether a classic write of `t`'s text waits for a move this page asked for that is taking `t`'s path away (`leavesByOwnMove`): it sends nothing now, since the move takes the file elsewhere and its answer takes the tab after it, and a write at the path the file left would put a second file there. The tab's life is recorded, so its text is written once the move ends or its answer takes the tab (`rearmWritesHeldByOwnMove`).
function ownMoveHoldsWrite(t: FileTab): boolean {
  if (!leavesByOwnMove(t.path)) return false;
  writesHeldByOwnMove.set(t.tabLifetimeId, t.id);
  return true;
}

/// Arms the autosave again for each tab whose classic write a move this page asked for held (`ownMoveHoldsWrite`), once no such move takes the tab's path away, as the end of a close's hold arms it (`releaseClassicWrites`): the write a Cmd+S, a close or a queued pass asked for is that autosave's, at the path the tab is at then. A tab of a life that closed is forgotten, and one still at a path such a move takes away waits on. A tab with no change left to write, or one a close holds, is left to what holds it: the close's end arms it.
function rearmWritesHeldByOwnMove(): void {
  for (const [lifetime, tabId] of [...writesHeldByOwnMove]) {
    const found = findFileTabById(tabId);
    const held = found?.tab.tabLifetimeId === lifetime ? found : null;
    if (held !== null && leavesByOwnMove(held.tab.path)) continue;
    writesHeldByOwnMove.delete(lifetime);
    if (held === null || writeHeldByClose(held.tab)) continue;
    if (classicAutosaveDue(held.tab)) scheduleAutosave(held.paneId, tabId);
  }
}

/// Asks again about each tab whose file a word said went while a move this page asked for took its path away (`ownMoveDefers`), once no such move takes that path away, where the tab is of the same life and still at that path. A tab a move captured as it stands (`heldByOwnMove`) is left to its entry, which takes the word up once it is released (`releaseEntries`, `takePutOff`). A pump checks its own file, and a tab with no live session is asked about at the files route (`checkFileIsThere`).
function askPathHeldAgain(): void {
  for (const [tabId, held] of [...pathHeldChecks]) {
    if (leavesByOwnMove(held.path) || heldByOwnMove(tabId)) continue;
    pathHeldChecks.delete(tabId);
    const t = liveFileTabById(tabId);
    if (t === null || t.tabLifetimeId !== held.lifetime || t.path !== held.path) continue;
    if (pumpedLoad(t)) pumpFor(t.id)?.absenceHint();
    else if (!isDocAttached(t)) checkFileIsThere(t.id, t.path);
  }
}

/// Takes the word put off for the tab `e` captured (`ownMoveDefers`), once: true where one was heard at the path the entry holds, in the tab's life.
function takePutOff(e: OwnMoveEntry): boolean {
  const held = pathHeldChecks.get(e.tabId);
  if (held === undefined || held.lifetime !== e.lifetime || held.path !== e.path) return false;
  pathHeldChecks.delete(e.tabId);
  return true;
}

/// Whether a move this page asked for that captured the tab of `tabId`, standing as captured (`entryTab`), still takes its path away: from the send until the answer maps the tab or the release of its entry, a word that its file is not at that path is the move's own. A tab opened, reloaded or replaced after the send is no such tab: what is said of its path is said of it.
export function heldByOwnMove(tabId: string): boolean {
  for (const e of heldEntries) if (e.tabId === tabId && entryTab(e) !== null) return true;
  return false;
}

/// Whether a move this page asked for that captured the tab of `tabId` still holds it as captured (`heldByOwnMove`), with its board held by `holder`: the same session object, or, for a holder with no session (the board's record with no session registered), no session and the same client id. Each entry is read as it stands now (`entryTab`) before it is compared, so a load that was reading at the send has adopted the session its install led the board to take. A word that the board's file went, heard through that holder while the move takes the path away, is the move's own, and the entry's release asks again (`LiveSessionKind.entryReleased`). A board opened or reopened after the send, one whose session changed since, and a word that names no holder have no such entry: what is said of the path is said of them.
export function heldByOwnMoveWith(tabId: string, holder: BoardHolder | undefined): boolean {
  if (holder === undefined) return false;
  for (const e of heldEntries) {
    if (e.tabId !== tabId || entryTab(e) === null || e.board === null) continue;
    const held = holder.session !== null ? e.board.session === holder.session : e.board.session === null && e.board.client === holder.client;
    if (held) return true;
  }
  return false;
}

/// Whether load `loads` of `t`, which found no file, is one a move this page asked for captured at its send and still takes the path of away (`heldByOwnMove`). Such a load is recorded as cut short by the move, for the tab's entry to take up.
function cutByOwnMove(t: FileTab, loads: number): boolean {
  if (tabLoadVersions.get(t.id) !== loads || !heldByOwnMove(t.id)) return false;
  loadsCutByOwnMove.set(t.id, { lifetime: t.tabLifetimeId, loads });
  return true;
}

/// Takes the cut of the load `e` captured, once: true where a move cut that load short (`cutByOwnMove`).
function takeCut(e: OwnMoveEntry): boolean {
  const cut = loadsCutByOwnMove.get(e.tabId);
  if (cut === undefined || cut.lifetime !== e.lifetime || cut.loads !== e.loads) return false;
  loadsCutByOwnMove.delete(e.tabId);
  return true;
}

/// Whether `path` is one a move this page asked for is taking away: a source
/// of such a move, or a path under a folder that is one (`ownMovesOut`).
export function leavesByOwnMove(path: string): boolean {
  for (const source of ownMovesOut.keys()) if (isAtOrUnder(path, source)) return true;
  return false;
}

/// `leavesByOwnMove`, read reactively: asked in a derived or an effect, it is asked again once a move this page asked for begins or ends. A tab's body asks it to offer no Save here at a path such a move is taking away.
export function pathLeavesByOwnMove(path: string): boolean {
  // Read for the dependency alone.
  void ownMovesChanged;
  return leavesByOwnMove(path);
}

/// What a Save here says where it wrote nothing because a move this page asked for is taking the tab's path away.
export const SAVE_HERE_MOVING_REASON = "a move of this file is still under way";

/// Whether a classic Save here at `path` writes nothing because a move this page asked for is taking that path away (`leavesByOwnMove`), which it then says. The file is where the move puts it and the move's answer takes the tab there, so a create at the path would put a second file where the first one left.
function saveHereRefusedByOwnMove(path: string): boolean {
  if (!leavesByOwnMove(path)) return false;
  notify(`Not saved: ${SAVE_HERE_MOVING_REASON}. Nothing was written.`);
  return true;
}

/// Whether `path` is `root` or a path under the folder `root`.
export function isAtOrUnder(path: string, root: string): boolean {
  return path === root || path.startsWith(`${root}/`);
}

/// A live session's attach was refused for good. The refusal does not say
/// why, and one reason is that the file is gone with no session left to say
/// so: the files route is asked whether the file is there, and a tab whose
/// file is not is marked missing. Nothing is loaded: a file that is there
/// was refused for another reason, which a load would only meet again at the
/// attach it leads to. A refusal of the board `holder` names, heard while a
/// move of this page's that captured the tab with that board still takes the
/// path away (`heldByOwnMoveWith`), is the move's own (no file is left there,
/// and the answer takes the tab to where it is), so nothing is asked then:
/// the entry's release asks about a tab it left at the path
/// (`ownMoveDefers`). Any other refusal, one that names no holder included,
/// is checked at once, a move out or not, and its check's answer is judged
/// by the same holder and by the sessions that took the tab's board since
/// (`boardFileChecks`), and by any resolution's answer that replaced the
/// tab's buffer since (`boardCheckReplacements`).
export function checkFileAfterRefusedAttach(tabId: string, path: string, holder?: BoardHolder): void {
  if (heldByOwnMoveWith(tabId, holder) && ownMoveDefers(tabId, path)) return;
  const before = fileCheckGenerations.get(tabId);
  checkFileIsThere(tabId, path);
  const generation = fileCheckGenerations.get(tabId);
  if (generation === undefined || generation === before) return;
  boardFileChecks.set(tabId, { generation, holder, takes: boardTakes.get(tabId) ?? 0 });
  boardCheckReplacements.set(tabId, { generation, replaced: tabBufferReplacements.get(tabId) });
}

/// The check of each tab that a board's refused attach began (`checkFileAfterRefusedAttach`), by tab id: its generation, the holder the refusal named, and the count of sessions that had taken the tab's board as it began (`boardTakes`). Only the tab's check of that generation is a board's. The entry goes as any check of the tab ends (`fileCheckAnswered`), as a later one begins (`nextFileCheckGeneration`) and as the tab's buffer ends (`noteBufferEnded`), so no holder is kept past the check that named it.
const boardFileChecks = new Map<string, { generation: number; holder: BoardHolder | undefined; takes: number }>();

/// The check of each tab that a board's refused attach began (`checkFileAfterRefusedAttach`), by tab id: its generation and how many resolution answers had replaced the tab's buffer as it began (`tabBufferReplacements`). The entry goes as the check ends (`fileCheckAnswered`) or a later one begins (`nextFileCheckGeneration`), and not as the tab's buffer ends (`noteBufferEnded`): a resolution's install that ends the buffer is what the entry is kept to tell.
const boardCheckReplacements = new Map<string, { generation: number; replaced: number | undefined }>();

/// How many live sessions have taken each tab's board, by tab id (`noteBoardTaken`). It only grows while the tab's buffer lasts and goes as that buffer ends (`noteBufferEnded`), with the board checks it is compared against: a session that took the board after a check began is told apart from none, whether or not it still holds the board.
const boardTakes = new Map<string, number>();

/// A live session took the board of tab `tabId`: a new session the drawing's kind made and registered for it, not one taken back within its release linger.
export function noteBoardTaken(tabId: string): void {
  boardTakes.set(tabId, (boardTakes.get(tabId) ?? 0) + 1);
}

/// Whether `check`, begun by a board's refused attach that named a holder (`boardFileChecks`), no longer speaks for the board: another session took the board since, as after a switch to Source and back on the same life, and that session answers for its file itself, a refusal of its own beginning a check of its own. That holds once the session left again too, as on a second switch to Source: what it heard of the file is newer than the check. A board no session took since, as one released to Source, still has its check's word.
function boardCheckSuperseded(check: FileCheck): boolean {
  const board = boardFileChecks.get(check.tabId);
  if (board === undefined || board.generation !== check.generation || board.holder === undefined) return false;
  return (boardTakes.get(check.tabId) ?? 0) !== board.takes;
}

/// Whether `check`, begun by a board's refused attach (`boardCheckReplacements`), began before a resolution's answer replaced the tab's buffer, as Reload from disk of a conflicted board does through the resolve route. Such an install runs no load, so the tab still stands as asked (`askedTab`), yet it now holds text the person chose after the check began, which the check was not asked about: nothing the check hears from then on, the answer of a read asked again after the install included, speaks for it.
function boardCheckResolvedSince(check: FileCheck): boolean {
  const board = boardCheckReplacements.get(check.tabId);
  return board !== undefined && board.generation === check.generation && tabBufferReplacements.get(check.tabId) !== board.replaced;
}

/// Whether a read `check` sent that found no file says the tab's file is gone. A board's refused attach's check (`boardFileChecks`) leaves its 404 to the tab's entry in a move this page asked for only while that entry still holds the board as the refusal's holder did (`heldByOwnMoveWith`), whose release asks again, and otherwise says the file is gone, a move out or not. Any other check is judged by its path (`noFileReadSaysGone`).
function fileReadSaysGone(check: FileCheck): boolean {
  const board = boardFileChecks.get(check.tabId);
  if (board === undefined || board.generation !== check.generation) return noFileReadSaysGone(check);
  boardFileChecks.delete(check.tabId);
  return askedTab(check) !== null && !(heldByOwnMoveWith(check.tabId, board.holder) && ownMoveDefers(check.tabId, check.path));
}

/// Ask the files route whether the file of the tab at `path` is there, and
/// mark the tab missing where it is not. Nothing is loaded. A word asked of
/// a path the tab has left asks nothing and ends none of the tab's checks:
/// the tab's latest is of the path it is at. A tab that was marked missing
/// has nothing left to ask, and the check ends. Otherwise a check of the tab
/// as it stands now begins and takes over from any check of the tab under
/// way (`beginFileCheck`), and every read it sends acts for that tab alone
/// (`askFileRoute`). A tab whose load is reading has the check wait for that
/// load: one that installs read the file itself and ends the check, and one
/// that fails leaves the read to the check.
///
/// The check takes over from one that waits to ask again, whose wait ends with the count of the waits it had, whether or not the tab's load is reading: those waits doubled for reads the earlier check sent, and this one has sent none, so its first wait, for a read that said nothing or for the load, is the first one, and each of its own after it is twice the last.
function checkFileIsThere(tabId: string, path: string): void {
  const before = findFileTabById(tabId);
  // A word asked afresh of a path the tab has left names nothing of the tab's checks.
  if (before !== null && before.tab.path !== path) return;
  if (!before || before.tab.path !== path || before.tab.fileMissing) {
    fileCheckAnswered(tabId);
    return;
  }
  // The earlier check's count is not this check's, a load reading or not: its first wait is the first one.
  endAskAgainWait(tabId);
  askFileRoute(beginFileCheck(before.tab));
}

/// What a read of whether a tab's file is there was asked for: the tab's id and life, the path asked of, the renames the tab had followed, the load whose text it held (`tabInstalledLoads`), how many resolution answers had replaced its buffer (`tabBufferReplacements`) and the times it had been told its file is gone (`missingMarks`). The answer is of the file at that path then, and speaks for that tab alone (`askedTab`).
interface FileAsked {
  readonly tabId: string;
  readonly lifetime: string;
  readonly path: string;
  readonly renames: number;
  readonly installed: number | undefined;
  readonly replaced: number | undefined;
  readonly missingMark: number;
}

/// A check of whether a tab's file is there, at the files route (`checkFileIsThere`, and the watcher's read or reload of a tab in `resolveMissingFileCheck`): the tab as the check found it as it began (`FileAsked`), and the check's generation (`fileCheckGenerations`). It is built once, as the check begins (`beginFileCheck`), and every step of the check carries it unchanged: the watcher's wait before it reads, its read or reload, each wait to ask again and each wait for a load that is reading. The check is asked only of a tab no pump holds, and a pump is bound only by a load that installs, so the load the tab holds stands for the tab's handle too.
interface FileCheck extends FileAsked {
  readonly generation: number;
}

function fileAsked(t: FileTab, path: string): FileAsked {
  return { tabId: t.id, lifetime: t.tabLifetimeId, path, renames: renamesFollowed(t.id), installed: tabInstalledLoads.get(t.id), replaced: tabBufferReplacements.get(t.id), missingMark: missingMarks.get(t.id) ?? 0 };
}

/// The generation of a check of tab `tabId` that begins: the tab's latest from here, so a check begun before it hears nothing more of the tab's.
function nextFileCheckGeneration(tabId: string): number {
  fileChecksBegun += 1;
  fileCheckGenerations.set(tabId, fileChecksBegun);
  // A watcher's word still waiting to read was the check this one takes over.
  endRemovalWait(tabId);
  // So was a board's refused attach's check, whose holder goes with it.
  boardFileChecks.delete(tabId);
  boardCheckReplacements.delete(tabId);
  return fileChecksBegun;
}

/// A check of `t`'s file at its path begins: it is the tab's latest from here, and one begun before it hears nothing more of the tab's.
function beginFileCheck(t: FileTab): FileCheck {
  return { ...fileAsked(t, t.path), generation: nextFileCheckGeneration(t.id) };
}

/// Whether `check` is still its tab's latest check, answered by nothing since.
function ownsFileCheck(check: FileCheck): boolean {
  return fileCheckGenerations.get(check.tabId) === check.generation;
}

/// Whether the tab `asked` names was told that its file is gone since the question was asked (`missingMarks`): by a save that met the file gone, a load that found none, or the workspace's root found gone. That word may be newer than any answer to the question, which then neither clears nor repeats it.
function markedMissingSince(asked: FileAsked): boolean {
  return (missingMarks.get(asked.tabId) ?? 0) !== asked.missingMark;
}

/// The tab `asked` names, where it still stands as the question found it: the tab of that id and life, at the path asked of with no rename followed since, holding the text of the same load. Null for a tab closed or opened again under the id, moved (back to the same path included), or given a load's text since: that load read the file itself, and an earlier read of the path says nothing of what the tab holds now.
function askedTab(asked: FileAsked): FileTab | null {
  const t = liveFileTabById(asked.tabId);
  if (t === null || t.tabLifetimeId !== asked.lifetime || t.path !== asked.path) return null;
  if (renamesFollowed(t.id) !== asked.renames) return null;
  if (tabInstalledLoads.get(t.id) !== asked.installed) return null;
  return t;
}

/// Sends the read of `check`, the first one or one asked again, while the check is its tab's latest (`ownsFileCheck`) and the tab stands as asked (`askedTab`). A tab that does not, or was marked missing, has nothing left to ask, and the check ends. A tab whose load is reading has the check wait and ask again: a load that installs reads the file itself and ends the check, and one that fails says nothing of it.
function askFileRoute(check: FileCheck): void {
  // A check answered or taken over since sends nothing, and leaves the wait of the one that took over as it is.
  if (!ownsFileCheck(check)) return;
  const t = askedTab(check);
  if (t === null || t.fileMissing) {
    fileCheckAnswered(check.tabId);
    return;
  }
  // A board's refused attach whose board another session took since asks nothing more: that session answers for the file.
  if (boardCheckSuperseded(check)) {
    fileCheckAnswered(check.tabId);
    return;
  }
  // Nor does one whose read had not gone out when a resolution's install replaced the tab's buffer, as a wait to ask again that passes after Reload from disk through the resolve route: the tab holds text the person chose after the check began, so a read would say nothing the check can act on and would only keep the tab unchecked while it is out.
  if (boardCheckResolvedSince(check)) {
    fileCheckAnswered(check.tabId);
    return;
  }
  // A load reads while it holds the tab's controller (`tabLoadControllers`), shown loading or not: a word that the file is gone stops the tab reading as loading and ends no read. A tab shown loading waits as well, controller or not: a load is under way for it or about to be, and the check reads once the tab is past loading.
  if (t.loading || tabLoadControllers.has(t.id)) {
    askFileCheckAgain(check.tabId, () => askFileRoute(check));
    return;
  }
  // The tab's load counter as the read goes out: a load begun after it may have read the file after the read did.
  const loads = tabLoadVersions.get(t.id);
  fileChecksUnanswered.add(t.id);
  void api.read(check.path).then(
    () => answerFileCheck(check, loads, "there"),
    (e: unknown) => answerFileCheck(check, loads, isMissingFileError(e) ? "gone" : "unsaid"),
  );
}

/// A read `check` sent while its tab's load counter stood at `loads` answered that the file is `read`: there, gone, or nothing of it (no answer within the bound, a transport error, another status).
function answerFileCheck(check: FileCheck, loads: number | undefined, read: "there" | "gone" | "unsaid"): void {
  // A check answered or taken over since owns nothing of the tab's: what its read heard may be older than what ended it.
  if (!ownsFileCheck(check)) return;
  // A board's refused attach whose board another session took since has no word left, whatever its read heard: that session answers for the file.
  if (boardCheckSuperseded(check)) {
    fileCheckAnswered(check.tabId);
    return;
  }
  // Nor has one checked across a resolution's install, whatever its read heard: the tab holds the text the person chose since.
  if (boardCheckResolvedSince(check)) {
    fileCheckAnswered(check.tabId);
    return;
  }
  // A file that is there ends the check, and so does a tab that no longer stands as asked: the answer is of what the tab held before.
  if (read === "there" || askedTab(check) === null) {
    fileCheckAnswered(check.tabId);
    return;
  }
  // A read that said nothing, or a 404 a load began after, is asked again; the next read waits out a load still reading.
  if (read === "unsaid" || tabLoadVersions.get(check.tabId) !== loads) {
    askFileCheckAgain(check.tabId, () => askFileRoute(check));
    return;
  }
  // Judged before the check ends, which lets go of the holder a board's refused attach named.
  const gone = fileReadSaysGone(check);
  fileCheckAnswered(check.tabId);
  if (!gone) return;
  const found = findFileTabById(check.tabId);
  if (found && !found.tab.fileMissing) markTabFileMissing(check.tabId);
}

/// The renames each file tab has followed (`rekeyEntry`, `followTabToPath`), by id.
const renameCounts = new Map<string, number>();

export function renamesFollowed(tabId: string): number {
  return renameCounts.get(tabId) ?? 0;
}

/// Whether a read asked for the tab `asked` names that found no file at the
/// path asked of says the tab's file is gone. It says so only of the tab as
/// it stood when it was asked (`askedTab`): a tab that has followed a rename
/// since is at another file, back at that path included, where the rename put
/// the file it left; one closed or opened again under the id is another tab;
/// and one a load gave text since holds what that load read. Nor does it
/// while a move this page asked for is taking the path away, since that
/// move's rename leaves no file there; the move's end asks again of a tab it
/// leaves at the path (`ownMoveDefers`).
function noFileReadSaysGone(asked: FileAsked): boolean {
  return askedTab(asked) !== null && !ownMoveDefers(asked.tabId, asked.path);
}

/// The wait of the watcher's word that the file of the tab of `check` was removed ran out, the word heard afresh or again (`armMissingFileCheck`): the word's check reads the file at the path it was of. It acts only while it is still the tab's latest (`ownsFileCheck`) and the tab stands as the word found it (`askedTab`): as the wait ends, once the tab's editor input is flushed, and as the read answers. One answered or taken over since owns nothing of the tab's, the record of checks unanswered and the wait of the check that took over included, so it does nothing. A tab that no longer stands as asked (closed or opened again under the id, renamed, back to the path included, or given a load's text) has nothing left to ask, and the check ends.
///
/// A tab told since the check began that its file is gone (`markedMissingSince`) has that answer: the check ends, and whatever it read neither clears that word nor says it again. A pump or a live session that takes the tab at any of those steps speaks for its path (`wordPassesToLiveWriter`): the word passes to it, and the check ends with nothing read, installed, marked or asked again. A Reload or Overwrite through the resolve route that replaced the tab's text since the check began (`tabBufferReplacements`) ends the check of a tab that held unsaved text once its read answers, with the tab left unmarked whatever the read heard: the person chose that text and its file time after the check began. The check keeps the count it began with, so a read it asks again after that install (`askMissingFileCheckAgain`) ends it the same way, though that read went out after the person's choice.
async function resolveMissingFileCheck(check: FileCheck): Promise<void> {
  const { tabId, path } = check;
  // A later word or check, or the watcher's word that the file is back, may have come while the word waited.
  if (!ownsFileCheck(check)) return;
  const before = askedTab(check);
  if (before === null) {
    fileCheckAnswered(tabId);
    return;
  }
  // A tab told since the check began that its file is gone, while the word waited or the check waited to ask again, has its answer, and the check ends unread.
  if (markedMissingSince(check)) {
    fileCheckAnswered(tabId);
    return;
  }
  // A pump that a load since the word made the tab's writer, or a live session that took the tab meanwhile (attached, connecting or reconnecting), speaks for the path: the word passes to it (`wordPassesToLiveWriter`), and the check ends unread, with nothing of the tab's editor touched.
  if (wordPassesToLiveWriter(before, path)) {
    fileCheckAnswered(tabId);
    return;
  }
  // Input an editor still holds is not in the buffer yet, so the tab would
  // read clean and the reload below would replace what was just entered.
  flushTabEdits([before]);
  // What the flush ran may have answered the word or begun a later check.
  if (!ownsFileCheck(check)) return;
  // Or left no tab standing as the word found it: one renamed, closed or given a load's text.
  const tab = askedTab(check);
  if (tab === null) {
    fileCheckAnswered(tabId);
    return;
  }
  // Or told the tab that its file is gone: the tab has that answer, newer than anything the check would read, and the check ends unread.
  if (markedMissingSince(check)) {
    fileCheckAnswered(tabId);
    return;
  }
  // Or let a live writer take the tab: the word passes to it, and the check ends unread.
  if (wordPassesToLiveWriter(tab, path)) {
    fileCheckAnswered(tabId);
    return;
  }
  // A load reading the tab (a first open, a Reload) reads the file itself: a read sent under it would be older than what the load installs or finds gone, and a reload would cut it short and drop what it read. So the check, whether it would read or reload, waits the load out and asks again, the same check. A load that installs ends it (`askedTab`), one that finds no file has told the tab so and ends it (`markedMissingSince`), and one that fails leaves the read to it. A load reads while it holds the tab's controller (`tabLoadControllers`), shown loading or not: a word that the file is gone stops the tab reading as loading and ends no read. A tab shown loading with no load reading has nothing to wait for, and its check reads.
  if (tabLoadControllers.has(tabId)) {
    askFileCheckAgain(tabId, () => askMissingFileCheckAgain(check));
    return;
  }
  if (holdsUnsavedText(tab)) {
    // Buffer is dirty. Don't clobber the user's in-flight typing; just
    // probe existence and clear / set fileMissing.
    // The tab's load counter as the read goes out: a load begun after it may have read the file after the read did.
    const loads = tabLoadVersions.get(tab.id);
    let read: "there" | "gone" | "unsaid";
    try {
      await api.read(path);
      read = "there";
    } catch (e) {
      // Any other error than a missing file's (no answer, a transport's,
      // another status) says nothing of the file.
      read = isMissingFileError(e) ? "gone" : "unsaid";
    }
    // A check answered or taken over while the read was out owns nothing of the tab's: the watcher's word that the file is back, or a later word or check, may be newer than what the read heard.
    if (!ownsFileCheck(check)) return;
    // A tab that no longer stands as asked ends the check: the answer is of what the tab held before.
    const current = askedTab(check);
    if (current === null) {
      fileCheckAnswered(tabId);
      return;
    }
    // A tab told since the check began that its file is gone keeps that word, whatever the read heard: the read may have been answered before the file went. The check ends with nothing passed on, cleared, marked or asked again, so the word is not said twice, and a Save here asked over it still writes.
    if (markedMissingSince(check)) {
      fileCheckAnswered(tabId);
      return;
    }
    // A pump or a live session that took the tab while the read was out speaks for its path: the word passes to it, and the check ends with the tab left as it is, neither cleared nor marked missing nor asked again.
    if (wordPassesToLiveWriter(current, path)) {
      fileCheckAnswered(tabId);
      return;
    }
    // A resolution's answer that replaced the tab's buffer since the check began (Reload from disk through the resolve route) installed the text and the file time the person chose after the check began, and the check ends with the tab left as it is, whatever the read heard. The count is the one the check began with, so a read asked again after that install (`askMissingFileCheckAgain`) ends it the same way, though it went out after the person's choice.
    if (tabBufferReplacements.get(tabId) !== check.replaced) {
      fileCheckAnswered(tabId);
      return;
    }
    // A read that said nothing, or a 404 a load began after, is asked again; the tab is left as it is.
    if (read === "unsaid" || (read === "gone" && tabLoadVersions.get(tabId) !== loads)) {
      askFileCheckAgain(tabId, () => askMissingFileCheckAgain(check));
      return;
    }
    fileCheckAnswered(tabId);
    if (read === "there") {
      // A load begun after the read went out read the file itself, and what it left stands, its missing mark included.
      if (tabLoadVersions.get(tabId) === loads) {
        current.fileMissing = null;
        current.error = null;
      }
      return;
    }
    // The read was of `path`: a tab a rename took from it meanwhile is not
    // missing the file it went with.
    if (noFileReadSaysGone(check)) markTabFileMissing(tabId);
    return;
  }
  // Clean buffer - full reload is safe. loadTabContent fires
  // markFileMissing on a genuine 404 in its catch branch, and keeps the text
  // of a missing tab that may be its only copy where the file is back with
  // other text (`fileBackUnderText`). A read that failed (no answer within
  // the load's bound, a transport error, another status) keeps the tab's
  // text and says nothing of the file, so the check is asked again. The
  // reload answers the word's check: what it reads installs or marks the tab
  // missing only while that check is still the tab's latest.
  const reload = loadTabContent(tabId, path, undefined, undefined, false, undefined, false, false, null, check);
  // The tab's load counter as the reload began, which it counts itself into before it reads: a load begun since superseded it.
  const reloadLoads = tabLoadVersions.get(tabId);
  const ended = await reload;
  // A reload superseded before it heard of the file says nothing of it, as one that failed does, and the load that superseded it may install nothing either.
  const superseded = ended === "ended" && tabLoadVersions.get(tabId) !== reloadLoads;
  // A check answered or taken over while the reload read owns nothing of the tab's: the watcher's word that the file is back, or a later word or check, may be newer than what the read heard.
  if (!ownsFileCheck(check)) return;
  // A tab told while the reload read that its file is gone has that answer: the check ends with nothing looked up or asked again. A reload that found no file ("missing") told the tab so itself, once, over the mark the check began with, having found no newer one just before (`loadTabContent`), and goes on to the lookup below. A mark past that one is another word's, said while the reload read or in the turns before the check took its end, and the lookup is that word's.
  const expectedMark = ended === "missing" ? check.missingMark + 1 : check.missingMark;
  if ((missingMarks.get(tabId) ?? 0) !== expectedMark) {
    fileCheckAnswered(tabId);
    return;
  }
  // A reload that said nothing of the file asks again while the tab stands as asked. A tab that no longer does has nothing left to ask, and the check ends: the reload was of what the tab held before.
  if ((ended === "failed" || superseded) && askedTab(check) !== null) {
    askFileCheckAgain(tabId, () => reloadCheckAgain(check));
    return;
  }
  fileCheckAnswered(tabId);
  // The file is looked up for the tab the reload marked missing alone: not one opened again under the id, nor one a rename took from the path.
  const live = liveFileTabById(tabId);
  if (live !== null && live.tabLifetimeId === check.lifetime && live.path === path && live.fileMissing) {
    void runSuggestReopenLookup(tabId, path, check.lifetime, expectedMark);
  }
}

/// The wait of the watcher's check `check` to reload the tab again ran out (`resolveMissingFileCheck`), its last reload having said nothing of the file: it failed, or a load begun since superseded it before it heard. A load still reading the tab reads the file itself, so the check waits it out: one that installs ends the check (`askedTab`), and one that fails leaves the reload to the check. A tab told since the check began that its file is gone (`missingMarks`), by a load that found none or a save that met the file gone, has its answer, and the check ends. Otherwise the word is heard again (`askMissingFileCheckAgain`).
function reloadCheckAgain(check: FileCheck): void {
  const t = ownsFileCheck(check) ? askedTab(check) : null;
  // A load reads while it holds the tab's controller (`tabLoadControllers`), shown loading or not. A tab shown loading waits as well, controller or not: a load is under way for it or about to be, and the check goes on once the tab is past loading.
  if (t !== null && (t.loading || tabLoadControllers.has(t.id))) {
    askFileCheckAgain(check.tabId, () => reloadCheckAgain(check));
    return;
  }
  if (t !== null && (missingMarks.get(t.id) ?? 0) !== check.missingMark) {
    fileCheckAnswered(check.tabId);
    return;
  }
  askMissingFileCheckAgain(check);
}

/// The wait of the watcher's check `check` to ask again ran out (`resolveMissingFileCheck`): while the check is still its tab's latest (`ownsFileCheck`) and the tab stands as asked (`askedTab`), the word is heard again, the same check with the waits it had (`armMissingFileCheck`). A tab that no longer stands as asked has nothing left to ask, and the check ends. A pump or a live session that holds the tab now speaks for its path: the word passes to it (`wordPassesToLiveWriter`), and the check ends with it.
function askMissingFileCheckAgain(check: FileCheck): void {
  if (!ownsFileCheck(check)) return;
  const stands = askedTab(check);
  if (stands === null) {
    fileCheckAnswered(check.tabId);
    return;
  }
  if (wordPassesToLiveWriter(stands, check.path)) {
    // The pump's own check speaks for the file now, or the session that keeps the word (`removalsHeard`), and with it the tab's text unchecked until it answers or ends: no record of this check is left behind it.
    fileCheckAnswered(check.tabId);
    return;
  }
  armMissingFileCheck(check);
}

/// Best-effort "did the file just move?" lookup. Runs after a
/// genuine missing-file detection. Requests exact-basename
/// candidates and drops the original path; only surfaces a
/// suggestion when there's a unique candidate. Ambiguous results leave
/// `suggestedPath` null so the user is steered to Find.
///
/// The lookup is for the tab of life `lifetime` as it was told its file is gone, its count of such words (`missingMarks`) at `mark`: the search takes a round trip, and what it found is offered to that tab alone, still under that word. A tab closed and opened again under the id is another tab, and one told again has a lookup of its own.
async function runSuggestReopenLookup(
  tabId: string,
  path: string,
  lifetime: string,
  mark: number,
): Promise<void> {
  const name = basename(path);
  if (!name) return;
  let candidates: string[] = [];
  try {
    const hits = await api.search(name, 5);
    candidates = hits
      .map((h) => h.path)
      .filter((candidate) => candidate !== path);
  } catch {
    // Search failure is non-blocking; missing-file UX is still
    // usable without the suggestion.
    return;
  }
  const found = findFileTabById(tabId);
  if (!found || !found.tab.fileMissing) return;
  if (found.tab.path !== path) return;
  if (found.tab.tabLifetimeId !== lifetime) return;
  if ((missingMarks.get(tabId) ?? 0) !== mark) return;
  found.tab.fileMissing.suggestedPath =
    candidates.length === 1 ? candidates[0] : null;
}

/// Try to reload the missing file at its ORIGINAL path. Used by the
/// missing-file panel's Re-open button. It asks first where the tab's text
/// may be its only copy (`askReopenOverText`), since this read and the pick
/// that follows it replace that text. Returns true when there is nothing
/// more to do: the load succeeded (the panel goes away in that branch), the
/// read failed another way, or the person kept the tab's text; false when
/// the file is still gone and the person agreed (the caller falls through
/// to FB navigation so the user can pick the moved file, with that answer).
export async function attemptInPlaceReopen(
  tabId: string,
): Promise<boolean> {
  if (!(await askReopenOverText(tabId))) return true;
  // A tab closed while it was asked has nothing left to re-open.
  const found = findFileTabById(tabId);
  if (!found) return true;
  const path = found.tab.path;
  found.tab.loading = true;
  const ended = await loadTabContent(tabId, path, undefined, undefined, true);
  const after = findFileTabById(tabId);
  // A read that failed another way says nothing of where the file is: the
  // tab keeps its missing state and its text, the status says the reload
  // failed, and no pick of a moved file starts over that.
  return after !== null && (after.tab.fileMissing === null || ended === "failed");
}

/// What a classic tab's Save here was asked over, to be asked again once its read of the path has answered: the tab the read was made for, or null where the answer is no longer that tab's to take, the file's text and its absence alike. The read takes a round trip or more, and the tab of the same life at the same path (`stillChosenFor`) can be another writer's by then, or missing another file: a load that began since may have installed other text or bound a pump, which is then the tab's one writer; a rename followed since, back to the path included, leaves the tab at the file that rename moved there; and a tab told again that its file is gone was told so of the file as it was then, not as the read found it.
function saveHereAsked(chosen: FileTab, path: string): () => FileTab | null {
  const loads = tabLoadVersions.get(chosen.id);
  const renames = renamesFollowed(chosen.id);
  const marks = missingMarks.get(chosen.id);
  return () => {
    const now = stillChosenFor(chosen, path);
    if (now === null || pumpedLoad(now)) return null;
    if (tabLoadVersions.get(now.id) !== loads) return null;
    if (renamesFollowed(now.id) !== renames) return null;
    return missingMarks.get(now.id) === marks ? now : null;
  };
}

/// Write a missing-file tab's buffer back to its own path: the missing state's
/// Save here. It reads the path first.
///
/// Where the file is gone, the write creates only (`createOnly`): it creates
/// the file and any folder above it that went with it, and a file that takes
/// the name after the read refuses the write as the write conflict, which the
/// tab meets as such. Against a server that reads no create only, the read is
/// the guard it was, and a file that takes the name between the read and the
/// write is replaced, as before.
///
/// Where the file is back, the tab is no longer missing it. A tab that holds
/// a token for the file saves as any save does, naming that token and its
/// base, so a file that holds the tab's base text takes the write and any
/// other is the write conflict. A tab that holds none writes nothing: the
/// file is another program's, and the tab meets it as the write conflict
/// from the read's answer, which no server can then replace by a write that
/// names no time. Its later saves create only.
///
/// A save the gate holds writes nothing, so it keeps the tokens a later
/// session judges the held push by.
export async function saveMissingTabHere(tabId: string): Promise<void> {
  const found = findFileTabById(tabId);
  if (!found || !found.tab.fileMissing) return;
  // A pumped tab's Save here is one exclusive create of the text its pump holds (`saveMissingReplicaHere`): nothing here reads, adopts or writes for it.
  if (pumpedLoad(found.tab)) return;
  if (closeBarrierRefuses({ lifetimes: [found.tab.tabLifetimeId] })) return;
  if (saveHereRefusedByOwnMove(found.tab.path)) return;
  notePersonWrite(found.tab.tabLifetimeId);
  const path = found.tab.path;
  let back: FileResponse | null;
  const asked = saveHereAsked(found.tab, path);
  try {
    back = await api.read(path);
  } catch (e) {
    if (!isMissingFileError(e)) {
      notify(`Save failed: ${(e as Error).message}`);
      return;
    }
    back = null;
  }
  const live = asked();
  if (!live || !live.fileMissing || closeRefusesWrite(live)) return;
  if (back !== null) {
    live.fileMissing = null;
    if (live.savedMtimeNs == null && live.savedMtime == null) {
      live.createOnly = true;
      showConflict({
        tabId,
        path,
        currentMtime: back.mtime ?? null,
        currentMtimeNs: back.mtime_ns ?? null,
        currentAuthorityVersion: back.authority_version ?? null,
        currentAuthorityEpoch: back.authority_epoch ?? null,
        diskConflicted: back.disk_conflicted ?? false,
      });
      return;
    }
  } else {
    // A move that began while the path was read left no file there by its own rename.
    if (saveHereRefusedByOwnMove(path)) return;
    if (!isDocSavePaused(live)) {
      live.savedMtime = null;
      live.savedMtimeNs = null;
      live.authorityVersion = null;
      live.authorityEpoch = null;
      live.diskConflicted = false;
    }
    live.createOnly = true;
  }
  // The save is the person's Save here until it ends, a running save it joins and the pass it queues behind that save included: a live-session kind that holds the tab's automatic writes lets this one through (`savesHere`).
  const lifetime = live.tabLifetimeId;
  savesHere.set(lifetime, (savesHere.get(lifetime) ?? 0) + 1);
  try {
    await performSave(live);
  } catch (e) {
    const after = tabOfLife(live) ?? live;
    sayClassicSaveFailure(after, e);
    notify(`Save failed: ${(e as Error).message}`);
  } finally {
    const left = (savesHere.get(lifetime) ?? 1) - 1;
    if (left > 0) savesHere.set(lifetime, left);
    else savesHere.delete(lifetime);
  }
}

/// The instruction a re-open by a pick shows while it waits for the user.
export const MISSING_FILE_REOPEN_STATUS = "Choose the moved file in Files to re-open this tab";

/// Whether the pick's instruction still shows. The status lives in the
/// store, which this module cannot import, so it is read through the status
/// bus.
export function missingFileReopenInstructionShows(): boolean {
  return statusShows(MISSING_FILE_REOPEN_STATUS);
}

/// Arm the re-open of a missing-file tab: the next file opened into its pane
/// replaces it. A "pick" waits for the user to choose the moved file in Files
/// and is live only while its instruction shows; an "open" ends when the
/// caller's own open settles, through `endMissingFileReopen`. `consented`
/// says the person already agreed to replace the tab's text
/// (`attemptInPlaceReopen` asked); otherwise the open asks first where that
/// text may be its only copy.
export function beginMissingFileReopen(tabId: string, by: "pick" | "open", consented = false): void {
  const found = findFileTabById(tabId);
  if (!found || found.tab.fileMissing === null) return;
  pendingMissingFileReopen = { tabId, by, consented };
  const node = layout.nodes[found.paneId];
  if (node?.kind === "leaf") {
    const match = findTabInPane(node, tabId);
    if (match) {
      node.side = match.side;
      setPaneActiveTabId(node, tabId, match.side);
    }
  }
  layout.activePaneId = found.paneId;
}

/// End the re-open of `tabId`; return whether it owned the armed request.
export function endMissingFileReopen(tabId: string): boolean {
  if (pendingMissingFileReopen?.tabId !== tabId) return false;
  pendingMissingFileReopen = null;
  return true;
}

/// Refresh a non-dirty tab's content from disk. Used by user-initiated
/// flows that intend to adopt the new disk content (e.g. file replace).
/// If the buffer is dirty, it is left alone. Not used for watcher events;
/// watcher events must not silently reload an open doc (see `flagExternalChange`).
///
/// Answers how the load ended, "unsaved" where the tab holds unsaved text
/// and none ran, or null where the tab is gone, so a caller can say that a
/// tab did not take the disk content, and why, rather than that it did.
export async function refreshTabFromDisk(tabId: string): Promise<RefreshEnd | null> {
  const before = findFileTabById(tabId);
  if (!before) return null;
  flushTabEdits([before.tab]);
  const found = findFileTabById(tabId);
  if (!found) return null;
  if (holdsUnsavedText(found.tab)) return "unsaved";
  return loadTabContent(found.tab.id, found.tab.path);
}

/// How a refresh of an open tab from disk ended: its load's end, or
/// "unsaved" where the tab holds unsaved text and was not reloaded.
export type RefreshEnd = LoadEnd | "unsaved";

/// A watcher event needs a banner on this open file's path. Do NOT reload:
/// replacing the doc snaps the caret to 1:1 while the user is typing.
/// Raise the dismissable "changed on disk" banner instead; the user opts
/// into the reload, or their next save hits the 409 conflict modal.
/// Applies to clean and dirty buffers
/// (workspace saves have their echoes dropped; standalone saves carry
/// their writer, and the watch handler skips this window's own echo).
export function flagExternalChange(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found) return;
  // A pumped tab takes external writes from its server, and attached tabs merge them live through the authority's reconciler; the banner is for the classic disk-mediated path only.
  if (pumpedLoad(found.tab) || isDocAttached(found.tab)) return;
  found.tab.externalChange = true;
}

/// Dismiss the "changed on disk" banner without reloading (the user
/// chose to keep editing). It re-raises on the next external write.
export function dismissExternalChange(tabId: string): void {
  const found = findFileTabById(tabId);
  if (found) found.tab.externalChange = false;
}

/// Adopt the live user-write bit carried on a watcher frame. chmod does not touch mtime, so neither the server's document reconciler nor the banner path ever surfaces a permission flip: without this the locked lamp and the editor's readOnly only ever re-sample on load.
export function applyFsWritable(tabId: string, writable: boolean): void {
  const found = findFileTabById(tabId);
  if (found) found.tab.fsWritable = writable;
}

export async function reloadTabFromDisk(tabId: string, byOp?: string): Promise<void> {
  if (barrierRefusesTab(tabId, byOp)) return;
  const found = findFileTabById(tabId);
  if (!found) return;
  await loadTabContent(found.tab.id, found.tab.path, undefined, undefined, false, byOp);
}

/// The changed-on-disk banner's Reload. Its load would install the file's
/// text over unsaved text where the file is there, so the person is asked
/// first, as Reload from disk asks (`forceReloadFromDisk`). A missing file's
/// text is kept by the load itself (`fileBackUnderText`).
export async function reloadChangedOnDisk(tabId: string, byOp?: string): Promise<void> {
  if (barrierRefusesTab(tabId, byOp)) return;
  const before = findFileTabById(tabId);
  if (!before) return;
  flushTabEdits([before.tab]);
  const found = findFileTabById(tabId);
  if (!found) return;
  if (found.tab.fileMissing === null && holdsUnsavedText(found.tab)) {
    await forceReloadFromDisk(tabId, byOp);
    return;
  }
  await loadTabContent(found.tab.id, found.tab.path, undefined, undefined, false, byOp);
}

/// Force-adopt the on-disk content for `tabId`, discarding whatever the buffer or the live authority holds instead. The user-initiated escape hatch (context-menu "Reload from disk", the conflict banner): a tab the server's live session serves (a pumped tab, an attached drawing) must adopt the disk SERVER-side through the resolve route -- the diverted GET would otherwise serve the stale authority right back -- while classic tabs simply re-fetch. Prompts before discarding unsaved edits or a conflict's authority side.
///
/// A tab a pump holds has its text stored as its recovery copy before anything is asked, so a reload never takes its only copy; where the reload is a load (the pump stopped or lost its file), the question says whether that copy is kept, and a load the person was told keeps it installs only over a copy of the text proved stored apart from the tab's lifetime (`loadTabContent`'s `keepsReplaced`).
///
/// A yes is carried out only as the reload the question described, by the resolve route or by a load (`sessionReloads`): where the tab's live session stopped, lost its file or took the tab while the question was open, nothing is installed and the tab keeps its text.
///
/// A yes to a reload by a load is the person's choice over the text the question was asked over. It is carried out only while the tab is of the same life at the same path with no close refusing it (`stillChosenFor`), no load began or ended since (each ends the question's choice, `beginDiskChoice` and `endTabLoad`), and the person made no edit since and left no input unread in its editor (`reloadConsentStands`); otherwise nothing is installed and the tab keeps its text.
///
/// A yes for a pumped tab, by either route, is carried out only where the person made no edit since, its editor holds no input left unread, and the tab shows the server text it showed as the question was asked (`pumpedPosition`); otherwise nothing is sent or installed and the tab keeps its text.
///
/// A pumped tab that reads clean is reloaded with no question asked. Where its editor still holds input once the flush has run, unread in a mounted body or a view of the hub (a composition, a read that threw, `tabInputAtRisk`), the reload would replace that input unseen, so the status line says so, nothing is sent or installed and the tab keeps its text.
export async function forceReloadFromDisk(tabId: string, byOp?: string): Promise<void> {
  if (barrierRefusesTab(tabId, byOp)) return;
  const before = findFileTabById(tabId);
  if (!before) return;
  flushTabEdits([before.tab]);
  const found = findFileTabById(tabId);
  if (!found) return;
  let t = found.tab;
  const copyKept = replicaReadingOf(t) === null ? null : storeCopyNow(t.tabLifetimeId).stored;
  let keepsReplaced = false;
  // A pumped tab asks by its pump's reading alone, which reads unsaved while the pump holds a disk conflict or anything unsettled (`holdsOnlyCopyText`): the conflict flag its load left on the tab can be stale, and no live session answers for it.
  const asks = holdsOnlyCopyText(t) || (replicaReadingOf(t) === null && (t.diskConflicted === true || isDocUnflushed(t.id)));
  if (asks) {
    const choice = diskQuestion(t, byOp);
    const throughSession = sessionReloads(t);
    const editsAtQuestion = localEditRevision(t.tabLifetimeId);
    const serverAtQuestion = pumpedPosition(t);
    const ok = await uiConfirm({
      title: "Reload from disk?",
      message: throughSession
        ? DOC_DISK_CONFLICT_BODY
        : copyKept !== null
          ? copyKept
            ? "This tab's text will be replaced by the file on disk. It stays available as a recovery copy."
            : "This tab's text could not be kept as a recovery copy and will be replaced by the file on disk."
          : holdsUnsavedText(t)
            ? "Unsaved changes in this tab will be replaced by the file on disk."
            : "This tab's text, which may be its only copy, will be replaced by the file on disk.",
      confirmLabel: throughSession ? "Use disk text (replace everyone's live edits)" : "Reload",
      destructive: true,
    });
    if (!ok) return;
    // The question took a turn or more: a move may have replaced the tab,
    // and the answer is not carried out for another tab opened under its id
    // or once a close froze it (`stillChosenFor`).
    const asked = choice.current();
    if (!asked) return;
    if (!reloadRouteStands(asked, throughSession)) return;
    if (!reloadConsentStands(asked, editsAtQuestion, serverAtQuestion)) return;
    t = asked;
    keepsReplaced = !throughSession && copyKept === true;
  } else if (replicaReadingOf(t) !== null && tabInputAtRisk(t.id)) {
    notify(`Reload from disk of ${t.path} was not applied: the tab's editor held input in progress. The tab keeps its text.`);
    return;
  }
  await takeDiskText(t, byOp, keepsReplaced);
}

/// Whether a Reload from disk the person said yes to still runs as its question described it, through the resolve route where `throughSession`, by a load otherwise (`sessionReloads`). A session that stopped or lost its file while the question was open would turn the yes into a load that replaces the text with no copy kept apart from the tab, and one that took the tab would turn it into a replacement of everyone's live edits; neither was asked about, so the status line says so, nothing is installed and the tab keeps its text.
function reloadRouteStands(asked: FileTab, throughSession: boolean): boolean {
  if (sessionReloads(asked) === throughSession) return true;
  notify(`Reload from disk of ${asked.path} was not applied: the tab's live session changed while the question was open. The tab keeps its text.`);
  return false;
}

/// Whether a yes to a Reload from disk question over `asked` is still the person's choice over what the tab showed as it was asked: the count of the person's edits then (`editsAtQuestion`) and, for a pumped tab, the server text it showed (`serverAtQuestion`, `pumpedPosition`), each read once the editor's pending input was taken in. A tab that reloads by a load is judged by the person's edits, and a pumped tab on either route by those and the server text it shows, so a yes given before an edit or another writer's change reached it replaces neither; otherwise the status line says so, nothing is sent or installed and the tab keeps its text. The editor's input is taken in again here, before the comparison, so input it still held at the yes counts as an edit since the question, and input that taking in leaves unread in any mounted body or view of the hub (a composition, `tabInputAtRisk`) refuses the yes as such an edit does, since the reload would replace it unseen.
///
/// A tab its live session reloads with no pump holding it is judged by that session's server instead (`stale_resolution`), and its editor's input is taken in under the resolution's hold, where it is given up and never sent (`sendResolution`), so nothing is taken in here.
function reloadConsentStands(asked: FileTab, editsAtQuestion: number, serverAtQuestion: { epoch: string; version: number } | null | undefined): boolean {
  const pumped = serverAtQuestion !== undefined;
  if (!pumped && sessionReloads(asked)) return true;
  flushTabEdits([asked]);
  const moved = tabInputAtRisk(asked.id) || localEditRevision(asked.tabLifetimeId) !== editsAtQuestion ||
    (pumped && !samePosition(pumpedPosition(asked), serverAtQuestion));
  if (moved) {
    notify(`Reload from disk of ${asked.path} was not applied: the tab changed while the question was open. The tab keeps its text.`);
    return false;
  }
  return true;
}

/// Whether a Reload from disk of `t` goes through the resolve route: a live
/// session holds the tab (attached, holding its saves in any state but
/// stopped, degraded past its reconnect grace included) or holds a disk
/// conflict over it. Such a session serves its own text to the files
/// route's read, so only the resolve route reads the disk.
///
/// A pump that still sends takes the answer by attaching again. One that stopped, lost its file or was left behind by a rename attaches no more, so its tab reloads by a load, which the person chose over the tab's text and which binds a new pump.
function sessionReloads(t: FileTab): boolean {
  const reading = replicaReadingOf(t);
  if (reading !== null) return reading.stop === null && !reading.missing;
  return isDocAttached(t) || t.diskConflicted === true || docSavePausedQueries.some((q) => q(t.id));
}

/// Tell the live sessions that a resolution's request to the resolve route
/// for `path` is out, or dealt with (`sendResolution`).
function resolutionIsOut(path: string, out: boolean): void {
  for (const hook of docResolvingHooks) hook(path, out);
}

/// Send a disk conflict's resolution for `path` and hand its answer to
/// `take`: the one way a choice of the page reaches the resolve route, the
/// dialog's Reload and Overwrite, Reload from disk and Overwrite disk alike.
///
/// The request names what the person chose over (`chosen`), and the server
/// takes the side only while its session holds that, refusing it otherwise
/// (`stale_resolution`). While the request is out no session of this page at
/// the path sends an edit (`resolutionIsOut`): the server discards what its
/// session there holds unwritten at a Reload, and writes it at an Overwrite,
/// when the request reaches it, which can be after a push the page sent
/// later. Text typed since the choice is not what the person gave up or
/// chose to write, so it is held, never the server's to discard, and no edit
/// the page sends after the choice makes the server refuse it. The hold
/// is by the path the request names, not the tab that asked: a second tab of
/// the file sends into the same document, and so does the session that takes
/// the tab once a rename has brought it back to the path. It ends once `take`
/// has dealt with the answer, at a refusal, or where the transport gives up
/// on the request, and what was held goes then; a refusal is the caller's to
/// handle, after the hold. `before` runs once the hold is on: a Reload
/// flushes the editor's pending input there, so what the person entered
/// before choosing is held, never sent, and is the text given up.
async function sendResolution(
  choice: DiskChoice,
  action: "reload" | "overwrite",
  chosen: ChosenOver,
  take: (live: FileTab, response: FileResponse) => void,
  before?: () => void,
): Promise<void> {
  const { path } = choice;
  resolutionIsOut(path, true);
  try {
    before?.();
    const response = await api.resolveSessionConflict(path, action, chosen);
    const live = choice.current();
    if (live) take(live, response);
  } finally {
    resolutionIsOut(path, false);
  }
}

/// The Reload itself, the person having chosen the file's text: through the resolve route where a session holds the tab, by a load otherwise. The request names what the tab shows as the person answers (`chosenOnTab`). `keepsReplaced`: the person was told the text a load replaces stays available as a recovery copy.
async function takeDiskText(t: FileTab, byOp?: string, keepsReplaced = false): Promise<void> {
  if (sessionReloads(t)) {
    const path = t.path;
    let over = t.content;
    let editsAt = personEditsOf(t);
    const chosen = chosenOnTab(t);
    if (chosen === null) {
      notify(notShownSentence("Reload from disk", path));
      return;
    }
    const choice = beginDiskChoice(t, byOp);
    try {
      await sendResolution(choice, "reload", chosen, (live, response) => {
        adoptDiskResolution(live, response, over, editsAt);
      }, () => {
        flushTabEdits([t]);
        over = (tabOfLife(t) ?? t).content;
        editsAt = personEditsOf(t);
      });
    } catch (e) {
      // 404 = no live session after all; the classic re-fetch below is
      // the honest fallback. Anything else means a LIVE session could
      // not adopt the disk (unreadable file) -- falling back would hit
      // the diverted GET and re-serve the stale authority as if it
      // were a reload, so surface the failure instead. A refusal over a
      // session that moved on is asked again, the hold off by then, so
      // what is typed while the question is open goes as any edit does.
      const live = choice.current();
      if (!live) return;
      if (isStaleResolution(e)) await askReloadAgain(choice);
      else if (!(e instanceof ApiError && e.status === 404)) notify(`Reload from disk failed: ${(e as Error).message}`);
      else await loadWhereNoSessionResolved(live, over, choice.byOp);
    }
    return;
  }
  // The person chose the file's text, asked first where the tab's may be its
  // only copy.
  await loadTabContent(t.id, t.path, undefined, undefined, true, byOp, keepsReplaced);
}

/// The resolve route refused a Reload from disk: the session had taken an edit after the person chose (another window's, or one this page sent after it gave up on an earlier Reload's request), or another session object holds the path, and nothing was discarded. The page reads the path once and asks again; a no, or a read that fails, sends nothing. Only while the tab is still at that path.
///
/// A yes names what the tab shows as the person answers, as the first yes did, and never what the read names: the read can hold text the editor has not shown (another writer's edit whose frame is still on the socket), and a Reload chosen over it would discard text the person never saw. For a tab its classic live session reloads, with no pump holding it, the yes stands over that writer's edit: where the editor has taken it by the yes, the request names it, and where it has not, the server refuses again and the page asks again.
///
/// The question describes the resolve route, so a yes given once the tab's live session stopped or lost its file installs nothing (`reloadRouteStands`).
///
/// A yes for a pumped tab is judged as the first question's is (`reloadConsentStands`), and never names text taken while this question was open: where the person made an edit meanwhile, its editor still holds input it could not take in, or another writer's change moved the server text the tab shows, nothing is sent and the tab keeps its text.
async function askReloadAgain(choice: DiskChoice): Promise<void> {
  const { path } = choice;
  const read = await readToAskAgain(path);
  // Opening another confirmation would cancel the person's newer question.
  if (confirmState.open) return;
  const shown = read === null ? null : takeConflictRead(choice, read);
  if (shown === null) return;
  flushTabEdits([shown]);
  const editsAtQuestion = localEditRevision(shown.tabLifetimeId);
  const serverAtQuestion = pumpedPosition(shown);
  const ok = await uiConfirm({
    title: "Reload from disk?",
    message: `${path} changed after Reload from disk was chosen, and nothing was reloaded. ${DOC_DISK_CONFLICT_BODY}`,
    confirmLabel: "Use disk text (replace everyone's live edits)",
    destructive: true,
  });
  const asked = choice.current();
  if (!ok || !asked || !reloadRouteStands(asked, true)) return;
  if (!reloadConsentStands(asked, editsAtQuestion, serverAtQuestion)) return;
  await takeDiskText(asked, choice.byOp);
}

/// A Reload whose resolve route found no session to resolve (404): the
/// session went, or let go of its file and of the text it held, as the GET
/// answers a session whose file went. The load reads the file, and one that
/// finds it gone met no file: the tab keeps the text that session let go,
/// unsaved and missing its file, and the conflict is over, as where a
/// resolution's answer met no file (`keepTextOverGoneFile`), since no session
/// holds one.
async function loadWhereNoSessionResolved(live: FileTab, over: string, byOp?: string): Promise<void> {
  await loadTabContent(live.id, live.path, undefined, over, false, byOp);
}

/// Resolve a retained session conflict in favor of the live authority:
/// the server's live text overwrites the external edit on disk. Destructive
/// for the OTHER writer's content, so it confirms like the reload half.
export async function overwriteDiskConflict(tabId: string, byOp?: string): Promise<void> {
  if (barrierRefusesTab(tabId, byOp)) return;
  const found = findFileTabById(tabId);
  if (!found || !overwritesDisk(found.tab)) return;
  await askOverwriteDisk(found.tab, DOC_DISK_CONFLICT_BODY, diskQuestion(found.tab, byOp));
}

/// Whether Overwrite disk can decide `t`'s disk conflict: a pumped tab's by its pump's reading alone, while that pump still holds the server's session at the path (`sessionReloads`), since the flag a load or a resolution's answer leaves on the tab can be stale; any other tab's by its own flag.
function overwritesDisk(t: FileTab): boolean {
  const reading = replicaReadingOf(t);
  if (reading !== null) return reading.conflict && sessionReloads(t);
  return t.diskConflicted === true;
}

/// Ask Overwrite disk's question with `message` and, on yes, send it, naming
/// what the tab shows as the person answers. The server refuses an Overwrite
/// chosen over a version the session has passed, or another session object,
/// and writes nothing: the page reads the path once and, where a disk
/// conflict still stands, asks again, and a yes again names what the tab
/// shows then, never what the read names, which the editor may not have
/// shown (`askReloadAgain`). The disk side it decides over is the freshest
/// word of it as the question is asked (`conflictDiskOf`): the read that
/// asked it again named one, which the sessions at the path and the tab
/// took. A side the conflict takes in while the question is open is a file
/// the person was not shown, so the yes names the side shown, which the
/// server refuses, and the question is asked again over the new side, as the
/// dialog's is. It sends nothing more where the conflict is over, the person
/// says no, or the read fails.
async function askOverwriteDisk(shown: FileTab, message: string, choice: DiskChoice): Promise<void> {
  const shownDisk = conflictDiskOf(shown);
  const ok = await uiConfirm({
    title: "Choose the live document or the disk file",
    message,
    confirmLabel: "Overwrite disk (revert external edits)",
    destructive: true,
  });
  if (!ok) return;
  // Asked again of the tab the layout holds once the question is answered:
  // a move may have replaced it, and the conflict may have ended or turned
  // into a choice meanwhile. The answer is for the tab the question was
  // about, and is not sent once a close froze that tab (`stillChosenFor`).
  const asked = choice.current();
  if (!asked) return;
  if (!overwritesDisk(asked)) return;
  const path = asked.path;
  const chosen = chosenOnTab(asked);
  if (chosen === null) {
    notify(notShownSentence("Overwrite disk", path));
    return;
  }
  choice = beginDiskChoice(asked, choice.byOp);
  try {
    // The disk side the conflict held as the question was asked is the file
    // this Overwrite decides over: the server refuses it where its conflict
    // took in another side since, at the same time included, or the file
    // changed.
    let disk = shownDisk;
    if (disk?.side === undefined) {
      const read = await readToAskAgain(path);
      if (!read || !takeConflictRead(choice, read)) return;
      disk = conflictDiskNamed(read) ?? disk;
    }
    await sendResolution(choice, "overwrite", overDisk(chosen, disk), (live, response) => {
      adoptConflictResolution(live, response, "server");
    });
  } catch (e) {
    if (!choice.current()) return;
    if (!isStaleResolution(e)) {
      notify(
        reportUncertainOutcome("Overwrite disk", e, null) ??
          `Overwrite disk failed: ${(e as Error).message}`,
      );
      return;
    }
    const read = await readToAskAgain(path);
    const live = read === null ? null : takeConflictRead(choice, read);
    if (!read || !live) return;
    if (read.disk_conflicted !== true) {
      notify(`Overwrite disk was not applied: ${path} changed after it was chosen, and its conflict with the disk is over.`);
      return;
    }
    // The conflict's disk side the read names is what the question asked
    // again decides over, unless a conflict frame names a later one before
    // the person answers, a drawing's as a document's: a read that names the
    // side the Overwrite was refused over is a word the server has not caught
    // up with, and the conflict takes the file in. The sessions at the path
    // took the read's side (`takeConflictRead`), and the tab takes it here.
    takeConflictDisk(live, read);
    if (confirmState.open) return;
    await askOverwriteDisk(live, `${path} changed after Overwrite disk was chosen, and nothing was written. ${DOC_DISK_CONFLICT_BODY}`, choice);
  }
}

/// Aggregate read-only state across the whole window: true iff
/// every leaf pane has at least one file tab AND every active
/// file tab is in read mode (either user-toggled `readMode` or
/// filesystem-locked via `!fsWritable`). Walks layout.nodes so
/// callers reading this from a $derived re-run when any of those
/// fields flip. Returns false when there are no open file tabs
/// at all (an empty workspace isn't conceptually "in read mode").
export function isWindowFullyReadOnly(): boolean {
  let sawFile = false;
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    if (paneTabs(node).length === 0) continue;
    const active = activeTabInPane(node);
    if (!active || active.kind !== "file") continue;
    sawFile = true;
    if (!active.readMode && active.fsWritable) return false;
  }
  return sawFile;
}

/// Look up every open tab for `path`, regardless of pane. The
/// watcher subscriber uses this to fan an external-edit event out
/// to the (potentially multiple) tabs viewing the same file.
export function tabsForPath(path: string): { paneId: string; tabId: string }[] {
  const out: { paneId: string; tabId: string }[] = [];
  for (const [paneId, node] of Object.entries(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "file" && t.path === path) {
        out.push({ paneId, tabId: t.id });
      }
    }
  }
  return out;
}

/// Rewrite tab paths in place after a rename/move: every open tab at `from`,
/// or under the folder `from`, moves to the same place under `to`, each as
/// a move this page asked for and answered in one turn moves the tabs it
/// captured (`rekeyEntry`). Editor state - buffer, cursor, dirty flag,
/// savedMtime - is preserved so the rename feels like a relabel rather than
/// a close+reopen.
export function rekeyTabsForRename(from: string, to: string): void {
  for (const e of captureEntries([from])) rekeyEntry(e, mappedPath(e.path, from, to));
}

/// Moves the tab `e` captured to `to`, where it still stands as captured (`entryTab`); false, with nothing changed, where it does not. The server already moved the bytes atomically; mtime stays valid for the moved file, so the next save's CAS check still works.
///
/// A tab that was dirty stays dirty: the user's unsaved buffer follows the
/// file. If the new path doesn't accept it (kind change, etc.) the next save
/// surfaces the failure beside the editor. Create-only goes with the tab
/// too: the renamed file is one the tab still holds no token for. The tab's
/// one caret key goes with it (`rekeyCaret`), and no other: each file of a
/// folder has its own tab's entry, and a caret no open tab follows stays.
///
/// A load running on a renamed tab reads the path the file left, and
/// its install would put that answer on a tab no longer on it, so the
/// load ends here (`followRenameWhileLoading`).
function rekeyEntry(e: OwnMoveEntry, to: string): boolean {
  const t = entryTab(e);
  if (t === null) return false;
  const before = t.path;
  rekeyCaret(before, to, untrack(openFileTabs).some((o) => o.id !== t.id && o.path === to));
  // What holds the tab live is keyed to the old path server-side: it is released at once and told the tab leaves its path, since text the server took and has not written stays with the object at that path, and the file that moved may never hold it.
  releaseDocSessionForTab(t.id, true, true);
  t.path = to;
  renameCounts.set(t.id, renamesFollowed(t.id) + 1);
  // A drawing parse reason depends on the path's format; a failed write
  // still names an unwritten buffer after a rename. The hold stays.
  if (!isExcalidraw(t.path) && t.saveError?.startsWith(DRAWING_PARSE_FAILURE_PREFIX)) {
    t.saveError = null;
  }
  // A load the move itself cut short, by renaming before its read
  // arrived, is taken up where a load still reading is.
  const cut = takeCut(e);
  // So is a read still out for a tab with no buffer of its own, loading or not. A word that its file is gone stops such a tab reading as loading and ends no read, and the read of the path it left installs nothing once it answers (`loadTabContent`): left alone, the tab would show an empty editor for a file nothing read.
  const unread = tabLoadControllers.has(t.id) && !holdsOwnBuffer(t);
  if (t.loading || cut || unread) followRenameWhileLoading(t, before, cut);
  return true;
}

/// A pumped tab whose pump proved its file at `to` follows it there, in the turn its pump's address moves (the guarded rekey of the pump's follow): the tab's path, its rename count, its caret's one key and its missing mark, and nothing else. The tab keeps its hub, its views, its pump and its text, and no other tab moves, one under the same folder included: each document follows its own move. A missing mark from the path it left is cleared outright, unlike a rename's (`clearMovedTabMissing`): the pump proved the file where the tab now is. A tab of another life, or one no longer at `from`, is left as it is, and the answer is false. The caller has checked the rest of what the pump's address holds, the rename count with it.
export function followTabToPath(tabId: string, lifetime: string, from: string, to: string): boolean {
  const t = liveFileTabById(tabId);
  if (t === null || t.tabLifetimeId !== lifetime || t.path !== from) return false;
  rekeyCaret(from, to, openFileTabs().some((o) => o.id !== tabId && o.path === to));
  t.path = to;
  renameCounts.set(tabId, renamesFollowed(tabId) + 1);
  if (t.fileMissing) t.fileMissing = null;
  return true;
}

/// End the load of a tab a rename moved from `before`: its read is of the
/// path the file left. A tab that holds unsaved text keeps it with the base
/// it descends from, as after a read that failed, and the status line says
/// so; any other tab (a clean buffer, a first open) is read again where the
/// file now is, a load that supersedes the one reading `before`. A re-open by
/// a pick reads another file, and a rename of the tab's own path (its
/// folder's) ends it the same way; the status line names the pick it ended.
/// A load the move itself cut short (`cut`: its read found no file at the
/// path the move was taking away) has ended and is taken up the same way.
function followRenameWhileLoading(t: FileTab, before: string, cut = false): void {
  const picked = tabLoadReopens.get(t.id);
  const ended = picked === undefined
    ? `Reload of ${before} ended: the file was renamed to ${t.path}.`
    : `Re-open of ${picked} ended: ${before} was renamed to ${t.path}.`;
  if (holdsUnsavedText(t)) {
    // A load the move cut short has ended already, and said nothing.
    if (!cut) endLoadKeepingText(t, `${ended} The tab keeps its text.`);
    return;
  }
  if (picked !== undefined) notify(ended);
  // A tab with no buffer of its own starts over as its open did. A missing state it was given is a word about the path it left and guards no text, and a load counts it as a buffer to keep, so a read that then failed would leave an empty editor where the error belongs. Loading, the read is a first load again, which may finish under a close that froze the tab.
  if (!holdsOwnBuffer(t)) {
    t.fileMissing = null;
    t.loading = true;
  }
  void loadTabContent(t.id, t.path);
}

/// Every file tab the layout holds, on either side of each pane; read
/// reactively.
export function openFileTabs(): FileTab[] {
  const out: FileTab[] = [];
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of [...node.tabs, ...(node.bTabs ?? [])]) if (t.kind === "file") out.push(t);
  }
  return out;
}

/// The close's reading of whether a tab may lose text (`closeState`), less
/// the unread input the registry counts itself. This module cannot import
/// it: it reads the live sessions, which import this module, so it registers
/// itself here at its load.
let closeReadsAtRisk: ((t: FileTab) => boolean) | null = null;

/// The close's reading registers its predicate here (null: none), so that
/// every tab a close holds at risk needs a recovery copy and Keep can be
/// proved for it.
export function registerCloseRisk(next: ((t: FileTab) => boolean) | null): void {
  closeReadsAtRisk = next;
}

registerRecoveryHost({
  openFileTabs,
  tabById: liveFileTabById,
  // A tab whose text has not arrived (its first load runs or failed) holds
  // only a placeholder, never text of its own. A push of the tab's still held
  // unconfirmed may carry text the file does not hold, session or none.
  protects: (t) => {
    const pumped = pumpedTabRisks(t);
    if (pumped !== null) return pumped.length > 0;
    return (t.saved !== undefined && holdsOnlyCopyText(t)) ||
      t.unresolvedLivePush === true ||
      isLocalUnflushed(t.id) ||
      saveInFlightOrFailed(t) ||
      closeReadsAtRisk?.(t) === true;
  },
  flushTabIds: editFlushTabIds,
  holdEdits: holdTabEdits,
  sendEdits: sendTabEdits,
  busy: (tabId) => hubFor(tabId)?.busy() === true,
  replicaOf,
});

// A lock manager that fails mid-life strands a pumped tab whose work is under ids the page can no longer prove: its one way on is the escape Keep my text as a copy offers, taken here at once. The copy is proved before the tab reloads under a fresh private allocator; where it cannot be, nothing reloads and the tab stays suspended with the same way out offered by hand.
onLifetimeChange((event, lifetime) => {
  if (event !== "stranded") return;
  const tab = untrack(() => openFileTabs().find((t) => t.tabLifetimeId === lifetime));
  if (tab !== undefined) keepReplicaTextAsCopy(tab.id);
});
