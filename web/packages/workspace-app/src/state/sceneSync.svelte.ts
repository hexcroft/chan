import { clientDetached } from "../api/clientSession";
import { onMobileTransportReplaced } from "../api/mobileRecovery";
import { installResumeWakeListeners } from "../wakeGap";
/// Live Excalidraw scene sessions: the client half of chan-server's
/// per-scene authority (`/api/scene/ws`). While a canvas tab is ATTACHED,
/// the server owns the scene and disk; local changes ride element-level
/// pushes (the authority merges by Excalidraw's version/versionNonce rule
/// and fans accepted values to the other attachments), remote changes
/// arrive as `update` frames the canvas reconciles, and saves become
/// flush confirmations instead of PUTs. When the channel is unavailable
/// the tab degrades to the classic autosave + CAS path with the last
/// flush token, once no unresolved push can race that replacement.
///
/// One SceneSession per TAB (not per path): the session outlives canvas remounts (cross-pane move) via a short release linger. There is no text to rebase: the canvas IS the local state, remote content applies through `reconcileElements`, and the session's shadow of the scene (its elements, appState and files) is what a canvas that binds after the frames landed is replayed, with the appState keys this window picked laid over the shadow's. That appState is also the one a push lays those keys over, as the push goes on the wire.
///
/// The canvas half plugs in through [`SceneCanvasBinding`]
/// (ExcalidrawCanvas.svelte implements it): the session drives the
/// binding from socket callbacks and the binding hands local deltas to
/// [`SceneSession.pushScene`]. Saved-state semantics are ack-based:
/// `tab.saved` advances to `tab.content` whenever a `push-ok` lands with
/// nothing left unpushed, and whenever the canvas mirrors its board into
/// the buffer while attached with nothing of its own unconfirmed, as after a
/// peer's edit, and again when Hybrid Nav settles on the tab that won,
/// so dirty keeps meaning "unconfirmed local changes" for every existing
/// consumer.
///
/// Import cycle note: tabs.svelte.ts consumes this module only through the live-session kind registered at the bottom, whose members are array slots it shares with the pumps' kind (state/docSyncReplica.svelte.ts), so the import edge points one way (sceneSync -> tabs) and the classic save path works even if this module never loads.

import { SvelteSet } from "svelte/reactivity";
import {
  createSocket,
  withTokenQuery,
  WS_RECONNECT_BACKOFF_MIN_MS,
  WS_RECONNECT_BACKOFF_MAX_MS,
} from "../api/transport";
import { api, sessionWindowId, type ConflictDisk } from "../api/client";
import { isDraftPath } from "./workspace.svelte";
import { newUuid } from "./ids";
import { isExcalidraw } from "./fileTypes";
import { readStorageFlag } from "./storage";
import { windowCaps } from "./windowCaps";
import type { FollowPhase, MoveEvidence } from "./replica/follow";
import { isCanonicalPath, isIntentId } from "./replica/wire";
import {
  BOARD_FOLLOW_REASON,
  BOARD_STOPPED_REASON,
  DOC_SAVE_SENTENCES,
  liveFileTabById,
  checkFileAfterRefusedAttach,
  draftHoldsClosedFileTab,
  followTabToPath,
  heldByOwnMoveWith,
  isClassicSaveRunning,
  isMissingFileError,
  markTabFileMissing,
  missingSpellOf,
  allPaneTabs,
  clearUnresolvedLiveSave,
  layout,
  noteBoardTaken,
  noteSavedStat,
  registerLiveSessionKind,
  renamesFollowed,
  scheduleAutosave,
  setTabDocState,
  tabBufferReplacementsOf,
  tabInstalledLoadOf,
  tabLoadOf,
  UNRESOLVED_LIVE_PUSH_REASON,
  withholdLiveSave,
  withholdUnresolvedLiveSave,
  type BoardHolder,
  type BoardMoveHandle,
  type DocSyncStatus,
  type FileTab,
  type PushSettlement,
  type ResolutionTook,
  type ResolvedText,
  type SourceWriteOutcome,
  noteLocalEdit,
} from "./tabs.svelte";

/// Feature flag. Default ON; localStorage `chan.scenesync = "0"` opts a
/// browser out, and the capability probe below silently turns everything
/// off against a pre-scene-sync server.
const SCENESYNC_FLAG_KEY = "chan.scenesync";
const SCENESYNC_DEFAULT_ON = true;

/// Keep the socket + shadow alive briefly after the owning canvas
/// releases; a cross-pane tab move is a full component remount and the
/// linger carries the session across the swap.
const SCENE_RELEASE_LINGER_MS = 250;

/// Reconnect grace, mirroring docSync: a socket drop shows as
/// `reconnecting` (classic autosave stays suppressed) for at most this
/// many attempts / this long, then the session degrades. Classic saves
/// resume only when no old push outcome remains unresolved; background
/// retries continue at capped backoff.
const SCENE_RECONNECT_GRACE_ATTEMPTS = 2;
const SCENE_RECONNECT_GRACE_MS = 3000;

/// A dial that produces no frame within this window counts as a failed
/// attempt.
export const SCENE_ATTACH_TIMEOUT_MS = 5000;

/// A socket awaiting its snapshot has this long after the hello before
/// classic saves resume. Thirty seconds carries about 2 MiB at 0.56 Mbit/s
/// while bounding a stalled attach that would otherwise withhold saves.
export const SCENE_SNAPSHOT_TIMEOUT_MS = 30_000;

/// Ceiling on a save-funnel flush await; covers the authority's ~800ms
/// flush debounce plus the write with margin.
export const SCENE_FLUSH_TIMEOUT_MS = 4000;

/// Bound on waiting for a push before considering a classic fallback.
/// Expiry leaves that fallback withheld until the push is acknowledged
/// or a fresh session snapshot reconciles it.
export const SCENE_FALLBACK_SETTLE_MS = 2000;

/// How long a release at once keeps the socket of this window's push on the
/// wire for that push's answer and the flush that writes it, or of a push
/// acked and not yet written for that flush (`awaitAnswerAfterRelease`): the
/// push's round trip and the authority's ~800ms flush debounce plus its
/// write, with margin.
export const SCENE_RELEASE_ANSWER_MS = 4000;

/// Outbound pointer cadence: trailing-edge throttle on pointer moves,
/// applied inside the session so every binding inherits it.
const SCENE_CURSOR_THROTTLE_MS = 100;

/// Client-side mirror of the server's text write limit (TEXT_WRITE_LIMIT,
/// 2 MiB), compared against the serialized buffer length as a cheap
/// gate; growth past the true limit mid-session is rejected loudly by
/// the authority and the session degrades.
const SCENE_MAX_LEN = 2 * 1024 * 1024;

/// Capability probe: the FIRST scene-ws connect that closes before any
/// frame latches "unsupported" module-wide. `null` = unknown.
let serverSupportsSceneSync: boolean | null = null;

export function sceneSyncEnabled(): boolean {
  // Live sessions are a workspace-tenant capability. The gate must fire
  // BEFORE any dial: on a standalone window the first failed connect would
  // latch the module off, a silently-correct state that masks a real
  // gating bug, so the window mode short-circuits it instead.
  if (!windowCaps.workspace) return false;
  if (serverSupportsSceneSync === false) return false;
  return readStorageFlag(SCENESYNC_FLAG_KEY, SCENESYNC_DEFAULT_ON);
}

/// Whether `tab` qualifies for a live scene session. Reads exactly the
/// fields the acquire/release $effect should track: path, mode, loading,
/// fileMissing and the hold on a refused text. Deliberately NOT content
/// (size is checked untracked at acquire time), NOT the refusal's reason
/// (a new reason is the same hold) and NOT readMode/fsWritable (read-only
/// tabs still attach, they just never send). Whether the layout closed the
/// tab under Hybrid Nav's draft is asked untracked too
/// (`draftHoldsClosedFileTab`).
export function isSceneSyncEligible(tab: FileTab): boolean {
  if (!sceneSyncEnabled()) return false;
  if (tab.loading || tab.fileMissing) return false;
  // A refused text stays with the classic save until a write of it lands.
  if (tab.refusedUnwritten) return false;
  if (tab.mode !== "canvas") return false;
  if (!isExcalidraw(tab.path)) return false;
  // Draft close/promote interleaves saves with file moves, so a draft
  // is excluded.
  if (isDraftPath(tab.path)) return false;
  // A closed board is not sent again, whatever still shows its canvas.
  if (draftHoldsClosedFileTab(tab.id)) return false;
  return true;
}

/// What a board's dial opts in to: move frames for the board's client id,
/// and with `resume` the id's binding from an earlier socket of its life.
export type BoardOptIn = { client: string; resume: boolean };

/// The scene socket's path and query. A board that opts in adds `move=1`,
/// its client id and, where it resumes that id, `resume=1`; one that does
/// not dials exactly what a board of the previous release dialed.
export function sceneWsPath(path: string, windowId: string, optIn?: BoardOptIn): string {
  const params = new URLSearchParams({ path, w: windowId, replace_retry: "1" });
  if (optIn !== undefined) {
    params.set("move", "1");
    params.set("client", optIn.client);
    if (optIn.resume) params.set("resume", "1");
  }
  return `/api/scene/ws?${params.toString()}`;
}

function sceneWsUrl(path: string, optIn: BoardOptIn | undefined): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  const p = withTokenQuery(sceneWsPath(path, sessionWindowId(), optIn));
  return `${proto}//${window.location.host}${p}`;
}

// ---- wire frames (pinned contract; serde tag = "type") --------------------
// Shapes match the serde pins in crates/chan-server/src/routes/scene.rs.

export type WireElement = Record<string, unknown>;
export type WireAppState = Record<string, unknown>;
export type WireFiles = Record<string, unknown>;

type ServerFrame =
  /// The first message of an accepted upgrade, which a server sends before
  /// it attaches the session. `onFrame` has no arm for it: as a socket's
  /// first frame it sets the latch, ends the attach window and starts the
  /// snapshot bound. A slow attach is not read as a dial that failed.
  | { type: "hello" }
  | {
      type: "snapshot";
      path: string;
      version: number;
      elements: WireElement[];
      appState: WireAppState;
      files: WireFiles;
      dirty: boolean;
      conflicted?: boolean;
      /// While `conflicted`, the disk file's time the conflict holds: what an
      /// Overwrite names, and null for a gone file. Absent from a server
      /// that names none.
      conflict_disk_mtime_ns?: string | null;
      /// While `conflicted`, that disk side's name, which an Overwrite names
      /// with the time. Absent from a server that names none.
      conflict_disk_side?: string;
      mtime_ns: string | null;
      size?: number;
      cursors: ScenePeerCursorFrame[];
      /// The client id the socket opted in with, which a server that takes a
      /// board's opt-in echoes on the socket's first snapshot. Absent from an
      /// older server and from a socket that did not opt in.
      client?: string;
    }
  | {
      type: "update";
      version: number;
      elements: WireElement[];
      appState?: WireAppState;
      files?: WireFiles;
    }
  /// `changed` says whether the push changed the authority's scene. The
  /// authority acks a push that changed nothing the same way and writes
  /// nothing after it, so only a true leaves the file behind the scene.
  | { type: "push-ok"; version: number; changed?: boolean }
  | { type: "retry-push"; replace: string }
  | ({ type: "cursor" } & ScenePeerCursorFrame)
  | { type: "cursor-gone"; id: number }
  | { type: "flush"; dirty: boolean; mtime_ns?: string | null; size?: number; error?: string }
  /// The disk side of the conflict the session holds moved: another program
  /// wrote, removed or created the file again. `disk_mtime_ns` is the file's
  /// time the conflict now holds, absent for a gone file, and `disk_side` the
  /// side's name. A conflict's start and end are a snapshot's `conflicted`
  /// and a resolution's frames and answer, never this frame.
  | { type: "conflict"; active: boolean; disk_mtime_ns?: string | null; disk_side?: string }
  | { type: "removed" }
  /// A move of the file a board's socket dialed, sent only to a socket that
  /// opted in: `from` is the path that socket dialed, `to` the file's own
  /// destination, `client` the board's id, `intent_id` the move's intent, and
  /// `done` says whether the move is answered at Done (a lookup's first
  /// answer) or still on its way (`judgeBoardAnswer`).
  | { type: "moved"; from: string; to: string; client: string; intent_id: string; done: boolean }
  | { type: "error"; message: string; reason?: string }
  | { type: "closed"; reason?: string };

export type ScenePeerCursorFrame = {
  /// Server attach id: unique per socket, NOT per window.
  id: number;
  /// window_id, the roster key that resolves a display name.
  w: string;
  x: number;
  y: number;
  tool?: string;
  selected?: string[];
};

export type ScenePeerCursor = {
  w: string;
  x: number;
  y: number;
  tool?: string;
  selected?: string[];
};

/// What a close reads of a drawing session: each term that keeps its tab at
/// risk, beside the tab's own (text that differs from its saved text, a
/// missing or gone file, a save in flight or failed, input not yet
/// captured), which the tab answers and this reading leaves out. A drawing
/// has no proof short of the file: only a clean flush or a snapshot that
/// says nothing is unwritten ends its own push's term. Another writer's
/// change alone, and a push that changed nothing, add none. The tab's marks
/// of a push in doubt and of text not known written are read here while a
/// session lives, since its frames are what end them; with no live session
/// the tab reads them itself.
export type SceneCloseReading = {
  /// A push of this window's on the wire.
  pushInFlight: boolean;
  /// A push of this window's whose outcome is not known, the session's or
  /// the tab's mark of one.
  unresolved: boolean;
  /// The tab's unsaved mark (`unresolvedLiveSave`) stands.
  unsavedMark: boolean;
  /// A push queued behind the one on the wire.
  queued: boolean;
  /// Elements or files handed back with no board bound to offer them.
  unboundClaims: boolean;
  /// AppState keys this window picked that no authority confirmed.
  appStateClaim: boolean;
  /// A push of this window's that changed the scene and is not known written.
  ownPushUnflushed: boolean;
  /// A change the attached board holds and has not offered.
  pendingCanvas: boolean;
  /// A release's wait for its push's answer or flush that speaks for the tab.
  releasedAnswerWait: boolean;
  /// A push an ended session of the tab left not known written.
  unflushedHandoff: boolean;
  atRisk: boolean;
};

/// How a wait on a session's close reading ended: nothing left at risk, a
/// transport with no socket up or dialing, the absolute deadline, or the
/// caller's signal.
export type SceneSettleOutcome = "settled" | "down" | "deadline" | "aborted";

type SceneSettleWaiter = {
  finish: (outcome: SceneSettleOutcome) => void;
};

/// The save line of a save refused for want of a board: the authority has
/// not said the file holds the scene, whether the save's wait ran out or the
/// session cannot ask, and no canvas is bound to save it from. It follows
/// "Not saved:" on the toolbar and "was not saved because" in a close's
/// question.
const UNBOUND_FALLBACK_REASON =
  "the server has not confirmed writing it, and this tab has no board open to save it from";

/// Error reasons that must not trigger a reconnect loop (the retry would
/// fail identically). Transient reasons (bad-scene, malformed-frame,
/// session-closed) recover through reconnect + snapshot instead.
const PERMANENT_ERROR_REASONS = new Set(["attach-failed", "doc-too-large"]);

/// Error reasons with which a server that takes a board's opt-in refuses to
/// bind the board's client id to the scene it dialed: it cannot verify the
/// board across a move (`move-unverified`), or a socket of another holds that
/// id (`client-id-in-use`). Either stops the board for its tab's life
/// (`stopOnRecord`) with what it claims kept, which is why neither is a
/// permanent error, whose stop ends the claims. `path-busy` is transient.
const BOARD_STOP_REASONS = new Set(["move-unverified", "client-id-in-use"]);

/// The save line of an automatic write a board's absent file holds
/// (`BoardRecord.absent`), while the tab is still missing that file.
const BOARD_ABSENT_REASON = "this drawing's file is gone; Save here writes it again";

/// Error reasons with which the server refuses a push whole and applies
/// none of it: a move holds the session it wrote for its rename (`moving`),
/// the server holds its editors for a storage reset (`resetting`), the
/// session let its file go (`removed`), the push is no scene (`bad-scene`),
/// or it is past the size limit (`doc-too-large`). Such a frame on the socket
/// of the push on the wire is that push's answer. Other reasons say nothing
/// of a push: a frame the server could not parse may have been any frame,
/// and a closed session's refusal follows a `closed` frame that already
/// stopped this one.
const PUSH_REFUSAL_REASONS = new Set(["moving", "resetting", "removed", "bad-scene", "doc-too-large"]);

/// The canvas half of a session (ExcalidrawCanvas.svelte implements it).
/// The session calls it from its socket's frames and closes, from the replay
/// `bindCanvas` makes when the canvas binds, from the save funnel
/// (`flushPendingLocal`, through `flush` and the waiters' check), from the
/// waiters' check, the force-reload prompt's query and the saved mark's check
/// (`hasPendingLocal`, the last reached from the canvas's own flush through
/// `bufferMirrored`), and from the roster hook (`collaboratorsChanged`).
export type SceneCanvasBinding = {
  /// Full authority state: reconcile every element (tombstones
  /// included) into the canvas, adopt appState, register files. The
  /// appState is the authority's with the keys of this window's claim laid
  /// over it. It is left out while a push of this window's that sends an
  /// appState is on the wire: the authority holds that one once it has
  /// applied the push, and the board already shows it. A key the board
  /// changed and has not offered yet is in no claim: the canvas keeps it over
  /// the handed appState while `keepsAppStateClaim` answers true, and offers
  /// it at its next flush.
  applySnapshot(elements: WireElement[], appState: WireAppState | undefined, files: WireFiles): void;
  /// Accepted values fanned from the authority.
  applyUpdate(f: {
    elements: WireElement[];
    appState?: WireAppState;
    files?: WireFiles;
  }): void;
  /// Peer pointers changed; read `peerCursorSnapshot()` and repaint the
  /// collaborators layer.
  collaboratorsChanged(): void;
  /// Anything a push would offer and `pushScene` has not been handed: a
  /// locally-changed element, an appState key this window changed, or a
  /// file the authority is not known to hold?
  hasPendingLocal(): boolean;
  /// Hand pending local deltas to `pushScene` now (the maybePush
  /// analogue; called after snapshots and when the save funnel needs
  /// quiescence).
  flushPendingLocal(): void;
  /// Forget that this payload was handed over. `pushScene` answers true for
  /// a coalesced push and for one on the wire, and neither has been
  /// acknowledged yet: a drop, or the next socket's first snapshot, throws
  /// both away. It takes the elements and the files `pushScene` did, because
  /// the canvas marks both on a true and a mark left in place keeps its part
  /// out of every later push: an element stays on the canvas having reached
  /// nobody, and a file leaves the authority holding an element that
  /// references bytes it does not have. An appState is not handed back: the
  /// session keeps it as this window's claim and offers it again itself.
  forgetBroadcast(elements: WireElement[], files?: WireFiles): void;
  /// Put the session's scene on the board in place of what the board holds:
  /// each element as the authority holds it, an element the authority lacks
  /// gone, the authority's appState, and its files; then mirror the board
  /// into the tab. What the board held beyond that scene is what the person
  /// gave up for it, so nothing of it is offered again (`tookDisk`).
  replaceScene(elements: WireElement[], appState: WireAppState, files: WireFiles): void;
};

// ---- session ---------------------------------------------------------------

const registry = new Map<string, SceneSession>();
/// Moves whenever a session joins or leaves `registry`, so an effect that
/// read a tab's answer (`localUnflushed`) runs again for the session that
/// came or went since. Written from a plain count, so a move made inside an
/// effect does not make that effect depend on it.
let registryRevision = $state(0);
let registryMoves = 0;
/// Counts the sessions made: each takes the count as its serial, which names
/// it to its tab life's record without the record holding it
/// (`BoardRecord.loadSession`).
let sessionsMade = 0;

/// The paths a resolution's request to the resolve route (a Reload's or an
/// Overwrite's) is out for, each with the number of such requests. The server
/// discards what its session at the path holds unwritten at a Reload, and
/// writes it at an Overwrite, when the request reaches it, and it can reach
/// it after a push the page sent later: a stroke drawn since the choice would
/// be taken and then discarded, which comes back to the board as another
/// writer's delete, or would move the session past the version the choice
/// named and have it refused. So no session at such a path sends a push
/// (`pushScene`, `drainQueued`), whichever tab it is for and whenever it took
/// its tab; what was held goes once the answer is in.
const resolutionsOut = new Map<string, number>();

/// A resolution's request for `path` is out, or its answer has been dealt
/// with. The last one in for a path lets the sessions there send again.
function resolutionOutAt(path: string, out: boolean): void {
  const n = (resolutionsOut.get(path) ?? 0) + (out ? 1 : -1);
  if (n > 0) {
    resolutionsOut.set(path, n);
    return;
  }
  resolutionsOut.delete(path);
  for (const session of [...registry.values()]) if (session.path === path) session.resolutionSettled();
}

/// What a drawing keeps across the sessions of one life of its tab (the
/// tab's `tabLifetimeId`): the claims of this window's that no authority has
/// confirmed and no live session holds, the appState keys it picked
/// (`appStateClaim`) and the elements and files handed back with no board
/// bound to offer them (`unboundClaims`). A key has no version, so nothing
/// but this claim can offer it again. A session takes the claims when it is
/// made for the life and puts back what it still holds when it is torn down
/// (`destroy`), so they pass to the life's next session however long the tab
/// goes without one: a rename releases the session of the old path at once
/// and the host acquires one for the new path, a switch to Source releases
/// the board until the person comes back, and a remount lingers. The record
/// is the one place a released session's claims go, so a claim it retires
/// has no other copy to come back from. Each claim keeps the revision of its
/// last change (`claimRevs`), counted by `claimRev` whether or not a session
/// holds it, which is how a write of the tab's text from Source tells the
/// claims it covers from those changed after it went out
/// (`sourceWriteSent`, `retireClaims`). A life of the tab's own never takes
/// another life's record, whatever tab id it carries: a reopen takes the
/// closed tab's id back as a new life. The record goes when its life ends,
/// at the tab's close or when a new life takes its id
/// (`dropEndedBoardRecords`).
///
/// The record also holds what every dial of the life opts in with
/// (`boardDial`): the board's client id, whether a server ever echoed it,
/// whether the life runs as a legacy board, and the terminal stop. And the
/// board's follow of a move of its file, which a session of the life that
/// takes the board after a switch to Source or a remount goes on with, and
/// which the record carries on itself on a socket of its own while no
/// session of the life is live (`RecordFollow`).
type BoardRecord = {
  readonly tabId: string;
  readonly lifetime: string;
  appStateClaim: WireAppState | null;
  unboundClaims: QueuedPush | null;
  /// Counts every change of the life's claims, an appState key, an element
  /// or a file joining them or changing in them, with a session or none
  /// (`stampClaims`).
  claimRev: number;
  /// The revision of each claim's last change: by appState key, element id
  /// and file id, for the claims of the life a session or the record holds.
  /// A claim that ends has its entry go with it.
  readonly claimRevs: ClaimRevisions;
  /// The client id the life's board dials with; null before its first dial.
  client: string | null;
  /// A socket's first snapshot echoed `client`, a move frame named it, or a
  /// move's answer from a server that may bind ids had the board look its
  /// file up by it or took its tab to the destination keeping it: the server
  /// bound it, or may hold it bound, so every later dial resumes it.
  admitted: boolean;
  /// The life's board opted in at a work-free open the server never
  /// admitted, and its first snapshot echoed nothing: an older server's.
  /// Every later dial of the life opts in to nothing.
  legacy: boolean;
  /// The server could not bind the board's id (`stopOnRecord`): no session
  /// of the life dials again.
  stopped: boolean;
  /// The move of the board's file the life follows, null with none.
  follow: BoardFollow | null;
  /// The record's own socket that carries the follow on while no session of
  /// the life is live (`followOnRecord`), null with none.
  own: RecordFollow | null;
  /// The first session the life took under a load of its tab: that load's
  /// counter (`tabLoadOf`) and the session's serial, null before the life
  /// took any. A session taken later under the same load, as after a switch
  /// to Source and back, is not the one that load led to (`moveHandle`). The
  /// serial names the session without keeping it, or its scene, past its
  /// teardown.
  loadSession: { readonly loads: number | undefined; readonly serial: number } | null;
  /// The record's follow proved the file gone from the path the tab is at
  /// (`RecordFollow.absent`), null otherwise: the tab is missing it, and
  /// every automatic write of the tab's text is held, since it would put the
  /// file back where it went from, while the tab stays missing it there
  /// (`absentHoldStands`), until the person's Save here lands or a load
  /// replaces the text.
  absent: BoardAbsence | null;
};

/// What the record's proof that the file went from the tab's path left: the
/// spell the tab's missing its file was in once the proof marked it
/// (`missingSpellOf`), which tells a tab still missing its file since, told
/// so again or not, from one that had its file and was told once more it is
/// gone; the address the tab was at; and whether a push of the board's left
/// in doubt was let go for the person's Save here
/// (`boardRefusesClassicWrite`).
type BoardAbsence = {
  readonly spell: number;
  readonly path: string;
  readonly renames: number;
  pushLifted: boolean;
};

/// The revision of each claim's last change, by kind of claim and its key:
/// an appState key, an element id, a file id (`BoardRecord.claimRevs`).
type ClaimRevisions = {
  readonly appState: Map<string, number>;
  readonly elements: Map<string, number>;
  readonly files: Map<string, number>;
};

/// What a write of a board tab's text from Source is fenced with as it goes
/// out (`sourceWriteSent`): the life it was sent for and the life's claim
/// revision then, the bound on the claims its landing covers.
type SourceWriteFence = { readonly lifetime: string; readonly rev: number };

/// The claims `ids`, of kind `kind`, of `record`'s life joined the life's
/// claims or changed in them now: one change of the life's claims, which
/// each of them takes as its revision.
function stampClaims(record: BoardRecord, kind: keyof ClaimRevisions, ids: Iterable<string>): void {
  let rev: number | null = null;
  for (const id of ids) {
    rev ??= ++record.claimRev;
    record.claimRevs[kind].set(id, rev);
  }
}

/// The claims `ids`, of kind `kind`, of `record`'s life ended: their
/// revisions go with them.
function dropClaimRevs(record: BoardRecord, kind: keyof ClaimRevisions, ids: Iterable<string>): void {
  for (const id of ids) record.claimRevs[kind].delete(id);
}

/// What is left of the claims of `record`'s life, the appState claim
/// `appState` and the elements and files `unbound` held for no board, once
/// each whose last change has a revision at or below `bound` retires, with
/// its revision. A claim changed since, of the same key or another, stays
/// with its own revision, and a claim no revision is known for is covered
/// only by an unbounded retirement. A part left whole is handed back as it
/// was, the same object.
function claimsLeftPast(
  record: BoardRecord,
  bound: number,
  appState: WireAppState | null,
  unbound: QueuedPush | null,
): { appState: WireAppState | null; unbound: QueuedPush | null } {
  const covered = (kind: keyof ClaimRevisions, id: string) => (record.claimRevs[kind].get(id) ?? Infinity) <= bound;
  let appStateLeft: WireAppState | null = null;
  if (appState !== null) {
    const retired = Object.keys(appState).filter((key) => covered("appState", key));
    dropClaimRevs(record, "appState", retired);
    const left = Object.entries(appState).filter(([key]) => !retired.includes(key));
    if (left.length > 0) appStateLeft = retired.length === 0 ? appState : Object.fromEntries(left);
  }
  let unboundLeft: QueuedPush | null = null;
  if (unbound !== null) {
    const retiredElements = [...unbound.elements.keys()].filter((id) => covered("elements", id));
    const retiredFiles = Object.keys(unbound.files ?? {}).filter((id) => covered("files", id));
    dropClaimRevs(record, "elements", retiredElements);
    dropClaimRevs(record, "files", retiredFiles);
    const elements = [...unbound.elements].filter(([id]) => !retiredElements.includes(id));
    const files = Object.entries(unbound.files ?? {}).filter(([id]) => !retiredFiles.includes(id));
    if (elements.length > 0 || files.length > 0) {
      unboundLeft = retiredElements.length === 0 && retiredFiles.length === 0
        ? unbound
        : { elements: new Map(elements), appState: null, claim: null, files: files.length > 0 ? Object.fromEntries(files) : null };
    }
  }
  return { appState: appStateLeft, unbound: unboundLeft };
}

/// Retire each claim `record` holds whose last change has a revision at or
/// below `bound`: an appState key, an element or a file the record keeps
/// while no session of the life is live. The text written or taken over them
/// represents or supersedes each one, so no session the life takes later
/// offers it, while a claim changed since, of the same key or another, stays
/// with its own revision (`claimsLeftPast`). Only the record's claims: a
/// session's are its own (`SceneSession.retireCoveredClaims`).
function retireClaims(record: BoardRecord, bound: number): void {
  const left = claimsLeftPast(record, bound, record.appStateClaim, record.unboundClaims);
  record.appStateClaim = left.appState;
  record.unboundClaims = left.unbound;
}

/// What is left of `claim`, an appState claim of `record`'s life, once a
/// push's ack retires each key it carried that is still at the revision it
/// had as the push went out (`revs`), with its revision. A key picked again
/// since has a later revision and stays, and so does every key the push did
/// not carry. A claim left whole is handed back as it was, the same object.
function appStateLeftPastAck(record: BoardRecord, claim: WireAppState | null, revs: ReadonlyMap<string, number>): WireAppState | null {
  if (claim === null) return null;
  const acked = Object.keys(claim).filter((key) => {
    const rev = revs.get(key);
    return rev !== undefined && record.claimRevs.appState.get(key) === rev;
  });
  if (acked.length === 0) return claim;
  dropClaimRevs(record, "appState", acked);
  const left = Object.entries(claim).filter(([key]) => !acked.includes(key));
  return left.length > 0 ? Object.fromEntries(left) : null;
}

/// A push of this window's, kept on its socket for its answer past the release
/// of the session that sent it, was acked (`awaitAnswerAfterRelease`): each
/// appState key it carried is the authority's, as at a live ack. The record
/// holds the claim the release left, and retires each such key still at its
/// revision (`appStateLeftPastAck`). Only the record's claim: a session the
/// life took since holds the claim itself, and the ack retires the same keys
/// there (`SceneSession.retireAckedClaim`), so a board back on its canvas
/// whose first snapshot comes after the ack neither lays an acked key over a
/// peer's newer value at that snapshot nor pushes it again. One whose first
/// snapshot came before the ack has laid the key and offered it already,
/// and the ack only ends its claim.
function retireAckedAppState(record: BoardRecord, revs: ReadonlyMap<string, number>): void {
  record.appStateClaim = appStateLeftPastAck(record, record.appStateClaim, revs);
}

/// What is left of the claim `push` carries once each key retires whose
/// revision as it joined the push (`QueuedPush.claimRevs`) is at or below
/// `bound` of that key; a key with no revision known stays. The same object
/// where none retires, and null where no key is left.
function claimLeftInPush(push: QueuedPush, bound: (key: string) => number): WireAppState | null {
  const claim = push.claim;
  if (claim === null) return null;
  const covered = Object.keys(claim).filter((key) => {
    const rev = push.claimRevs?.get(key);
    return rev !== undefined && rev <= bound(key);
  });
  if (covered.length === 0) return claim;
  const left = Object.entries(claim).filter(([key]) => !covered.includes(key));
  return left.length > 0 ? Object.fromEntries(left) : null;
}

/// A board's follow of a move of its file. It starts from the server's word
/// that the file moved: a `moved` still on its way on a socket the board took
/// (the old path is looked up), or one answered at Done as a dial's first
/// answer (its destination is probed). Each dial of a follow is attach-only:
/// the board's id with `resume=1`, nothing sent before the socket's first
/// snapshot echoes it. The follow ends at the first snapshot it takes: one at
/// the path the tab is at says the file is there (the move aborted, or the
/// probe came back to it), and one at a destination moves the board and its
/// tab there in one turn (`settleFollow`). Anything that proves neither stops
/// the board (`stopOnRecord`).
type BoardFollow = {
  /// The path the tab was at when the follow started, and the renames it had
  /// followed then: the address a commit moves. A tab that is no longer there
  /// has left the follow behind.
  readonly from: string;
  readonly renames: number;
  phase: FollowPhase;
  /// The path the current phase dials: the old path, then the destination
  /// the last confirmed answer named.
  target: string;
  /// The intent of each move answered at Done, in order.
  readonly hops: string[];
  evidence: MoveEvidence;
};

/// A follow takes at most this many moves answered at Done: a ninth distinct
/// one stops the board, as a document's follow stops.
const BOARD_FOLLOW_MAX_HOPS = 8;

/// One socket of a board, as its answers are read: the path it dialed, the
/// client id it opted in with, whether the frame read is its first answer
/// after the hello, and whether it counts as answered: its first snapshot
/// echoed the board's id, taken on a session's socket, or held for the
/// no-file rule's wait on a session's socket or the record's.
type BoardAttempt = {
  readonly path: string;
  readonly client: string | null;
  readonly firstAnswer: boolean;
  readonly answered: boolean;
};

/// What a board does with an answer on a socket while it follows a move, or
/// with a `moved` at any time:
/// - `hop`: a move answered at Done, as the dial's first answer: its
///   destination is probed next.
/// - `redial`: the phase is dialed again in backoff; with `hint`, a move still
///   on its way on a socket the board took, whose old path is looked up.
/// - `abort`: a snapshot at the path the tab is at: the file is there, and the
///   follow ends with nothing moved.
/// - `commit`: a snapshot at a destination: the board and its tab move there.
/// - `absent`: the old path says its file went, or refuses the attach. Its
///   word that the file went ends the follow, and a live board takes it as it
///   would with no follow; a refusal is read first by the record
///   (`RecordFollow.checkRefusal`), whose own socket reads both as the file
///   gone from where the tab is (`RecordFollow.absent`).
/// - `stop`: nothing proves where the file is (`stopOnRecord`).
type BoardFollowVerdict =
  | { readonly kind: "hop"; readonly to: string; readonly intent: string }
  | { readonly kind: "redial"; readonly hint: boolean }
  | { readonly kind: "abort" | "commit" | "absent" | "stop" };

const FOLLOW_STOP: BoardFollowVerdict = { kind: "stop" };

/// Reads `f` on the socket `attempt` describes, for a board following
/// `follow` (null with no follow). Null where the frame is not the follow's
/// to read, and the board takes it as it would with no follow. A snapshot is
/// read here only once its echo and the no-file rule passed (`onSnapshot`).
function judgeBoardAnswer(follow: BoardFollow | null, attempt: BoardAttempt, f: ServerFrame): BoardFollowVerdict | null {
  switch (f.type) {
    case "moved":
      return judgeBoardMoved(follow, attempt, f);
    case "snapshot":
      if (follow === null) return null;
      if (f.path !== attempt.path) return FOLLOW_STOP;
      return follow.phase === "old-path" || attempt.path === follow.from ? { kind: "abort" } : { kind: "commit" };
    case "removed":
      if (follow === null) return null;
      // A destination that holds no file proves nothing there.
      return follow.phase === "probe" ? FOLLOW_STOP : { kind: "absent" };
    case "error":
      if (follow === null) return null;
      if (f.reason === "path-busy") return { kind: "redial", hint: false };
      if (f.reason !== "attach-failed" && f.reason !== "removed") return null;
      // A refused attach at a destination proves nothing there, and the file
      // route is not asked of a path the tab is not at.
      return follow.phase === "probe" ? FOLLOW_STOP : { kind: "absent" };
    default:
      return null;
  }
}

/// A `moved` is word of a move only with every field well formed, the board's
/// own id and the path its socket dialed as `from`. Answered at Done it is
/// only ever a dial's first answer; on its way, only on a socket its attempt
/// counts as answered (`BoardAttempt`), and never moves a probe back to the
/// old path. Any other is no word the board can stand on.
function judgeBoardMoved(follow: BoardFollow | null, attempt: BoardAttempt, f: Extract<ServerFrame, { type: "moved" }>): BoardFollowVerdict {
  if (f.client !== attempt.client || f.from !== attempt.path || !isIntentId(f.intent_id) || !isCanonicalPath(f.to) ||
      f.to === f.from || typeof f.done !== "boolean") {
    return FOLLOW_STOP;
  }
  if (f.done) return attempt.firstAnswer ? { kind: "hop", to: f.to, intent: f.intent_id } : FOLLOW_STOP;
  return attempt.answered && follow?.phase !== "probe" ? { kind: "redial", hint: true } : FOLLOW_STOP;
}

/// Take a move answered at Done on `follow`, `record`'s: its destination is
/// probed next, and the server, which resolved the move by the board's id,
/// bound that id. False, with nothing taken, for a move the follow already
/// took or one past the limit, either of which stops the board.
function hopBoardFollow(record: BoardRecord, follow: BoardFollow, hop: { readonly to: string; readonly intent: string }): boolean {
  if (follow.hops.includes(hop.intent) || follow.hops.length >= BOARD_FOLLOW_MAX_HOPS) return false;
  follow.hops.push(hop.intent);
  follow.phase = "probe";
  follow.target = hop.to;
  follow.evidence = "done";
  record.admitted = true;
  return true;
}

/// Board records by tab life.
const boardRecords = new Map<string, BoardRecord>();

/// The record of `tab`'s life, an empty one for a life that has none yet.
function boardRecordOf(tab: FileTab): BoardRecord {
  let record = boardRecords.get(tab.tabLifetimeId);
  if (record === undefined) {
    record = {
      tabId: tab.id, lifetime: tab.tabLifetimeId, appStateClaim: null, unboundClaims: null, claimRev: 0,
      claimRevs: { appState: new Map(), elements: new Map(), files: new Map() },
      client: null, admitted: false, legacy: false, stopped: false, follow: null, own: null, loadSession: null, absent: null,
    };
    boardRecords.set(tab.tabLifetimeId, record);
  }
  return record;
}

/// The tab of `record`'s life as the layout holds it, null once that life
/// closed, also where a tab reopened under its id since.
function tabOfRecord(record: BoardRecord): FileTab | null {
  const tab = liveFileTabById(record.tabId);
  return tab !== null && tab.tabLifetimeId === record.lifetime ? tab : null;
}

/// Whether `record`'s follow is of the file its tab is at: the tab of the
/// life is open where the follow started, with no rename followed since. A
/// tab a rename of the page's took elsewhere has left the follow behind.
function followIsCurrent(record: BoardRecord): boolean {
  const follow = record.follow;
  const tab = tabOfRecord(record);
  return follow !== null && tab !== null && tab.path === follow.from && renamesFollowed(tab.id) === follow.renames;
}

/// Whether the hold `record`'s absent file left stands (`BoardRecord.absent`):
/// the tab of the life is still missing its file in the very spell the
/// record's proof marked, at the address it was at then. Another word that
/// the file is gone while the tab stays missing it (a check whose read finds
/// no file, a load that finds none) goes on with that spell, and the hold
/// stands. The mark can clear with no write landing and no load replacing
/// the text: the person's Save here finds a file there and asks about it, a
/// check of the file reads it there, or a load keeps the tab's text over a
/// file back there. A mark after that begins another spell, and a rename the
/// page followed takes the tab to another path. None of these leaves the
/// record anything to hold.
function absentHoldStands(record: BoardRecord): boolean {
  const absent = record.absent;
  const tab = tabOfRecord(record);
  if (absent === null || tab === null) return false;
  const marked = tab.fileMissing != null && missingSpellOf(tab.id) === absent.spell;
  return marked && tab.path === absent.path && renamesFollowed(tab.id) === absent.renames;
}

/// Why `record`'s life holds a classic write of its tab's text, as its save
/// line says it, or null where it holds none: its board follows a move of
/// the file the tab is at, which may have left that path, or the server
/// could not bind the board (`stopOnRecord`), whose edits stay in the tab
/// until the person reopens or reloads it; and, but for the person's Save
/// here (`saveHere`), the follow proved the file gone from where the tab is
/// and the tab is still missing it there (`absentHoldStands`). A session's
/// degrade, a socket's silence and a save's wait all leave this standing, so
/// no path to the classic write is open meanwhile. A record holding claims
/// alone holds nothing.
function boardHoldReason(record: BoardRecord, saveHere: boolean): string | null {
  if (record.stopped) return BOARD_STOPPED_REASON;
  if (followIsCurrent(record)) return BOARD_FOLLOW_REASON;
  return absentHoldStands(record) && !saveHere ? BOARD_ABSENT_REASON : null;
}

/// Whether `record`'s life holds a classic write of its tab's text asked for
/// now (`boardHoldReason`), saying why on the tab's save line where it does,
/// so a Cmd+S or an autosave it holds is never refused unsaid.
///
/// An absent file's hold that no longer stands ends here, with its line, and
/// the record keeps nothing of it, so a later mark of the tab brings no hold
/// back (`endAbsence`).
///
/// The person's Save here under that hold creates the file at the path the
/// server just answered had none, and a push of the board's left in doubt
/// (`unresolvedLivePush`) is let go for it: no tab missing its file takes a
/// session whose first snapshot could answer that push, so it would hold the
/// person's one way to write the text for good. The push went on a socket to
/// the session of the file that left the path, which has let that file go or
/// gone with it, and that socket is closed: it lands nowhere a create at the
/// path can be undone by, and a create replaces no file. Any write asked once
/// the hold has ended, with no write of the text landing since, finds the
/// push in doubt again (`endAbsence`).
function boardRefusesClassicWrite(record: BoardRecord, saveHere = false): boolean {
  const tab = tabOfRecord(record);
  if (record.absent !== null && !absentHoldStands(record)) endAbsence(record, tab, true);
  const reason = boardHoldReason(record, saveHere);
  if (reason === null) {
    if (saveHere && record.absent !== null && tab?.unresolvedLivePush === true) {
      liftReleaseHold(tab);
      record.absent.pushLifted = true;
    }
    return false;
  }
  if (tab !== null) tab.saveError = reason;
  return true;
}

/// Take the follow's line off `tab`'s save line: the follow it named ended.
function endFollowLine(tab: FileTab): void {
  if (tab.saveError === BOARD_FOLLOW_REASON) tab.saveError = null;
}

/// End the hold `record`'s absent file left on `tab`, its tab of the life,
/// with its line. Where the hold ended with no write of the text landing and
/// no load replacing it (`unanswered`), a push in doubt let go for the
/// person's Save here is in doubt again: the tab can take a session again,
/// whose snapshot answers it, and the push may yet land where the tab's next
/// write goes.
function endAbsence(record: BoardRecord, tab: FileTab | null, unanswered: boolean): void {
  const absent = record.absent;
  record.absent = null;
  if (absent === null || tab === null) return;
  if (tab.saveError === BOARD_ABSENT_REASON) tab.saveError = null;
  if (unanswered && absent.pushLifted) withholdUnresolvedLiveSave(tab);
}

/// End the hold an absent file left on tab `tabId`'s life, with its line: the
/// person's Save here wrote the file again, or a load replaced the text.
function endAbsentHold(tabId: string): void {
  const tab = liveFileTabById(tabId);
  const record = tab === null ? undefined : boardRecords.get(tab.tabLifetimeId);
  if (tab !== null && record !== undefined) endAbsence(record, tab, false);
}

/// Drop the records of tab `tabId` from every life but `kept`, with any
/// socket of their own: the tab closed (`kept` undefined), or a new life
/// took its id.
function dropEndedBoardRecords(tabId: string, kept: string | undefined): void {
  for (const [lifetime, record] of boardRecords) {
    if (record.tabId !== tabId || lifetime === kept) continue;
    record.own?.close();
    boardRecords.delete(lifetime);
  }
}

/// Sessions released at once with a push of theirs on the wire, or acked and
/// not yet written, whose socket stays for that push's answer or its flush
/// (`awaitAnswerAfterRelease`), by tab: the last such release of each tab,
/// which alone speaks for it. Such a tab is protected while its wait runs
/// and protects it (`waitProtectsTab`), and a move here moves
/// `registryRevision`.
const releasedAwaitingAnswer = new Map<string, SceneSession>();

/// Tabs whose session ended with a push of this window's that changed the
/// scene and that the authority had not said it wrote (`ownPushUnflushed`),
/// at the release or at the end of a release's wait: the authority may still
/// hold that change alone, so the tab is protected as its session protected
/// it (`localUnflushed`), and nothing marks it unsaved. A session's flush or
/// snapshot that says the scene is written ends it, as do a classic save
/// that lands, a Reload, a load and the tab's close (`forgetReleasedPush`).
const unflushedAfterRelease = new SvelteSet<string>();

/// `tabId`'s text is written or replaced: a classic save landed, a Reload or
/// a load took the file's text, or the tab closed. A push a released session
/// of the tab made protects none of it from here, and a release's wait still
/// running protects nothing while it runs, takes no answer as unwritten and
/// hands nothing on when it ends. A closed tab's wait ends now: a reopen
/// takes the tab's id back for a tab of its own, which an end later on would
/// read as this one.
function forgetReleasedPush(tabId: string): void {
  unflushedAfterRelease.delete(tabId);
  const waiting = releasedAwaitingAnswer.get(tabId);
  if (waiting === undefined) return;
  waiting.forgetOwnPush();
  registryRevision = ++registryMoves;
  if (liveFileTabById(tabId) === null) waiting.endAnswerWait(true);
}

/// The buffer each drawing tab left its board with for Source, by tab, which
/// its return compares its text with (`sceneBoardBack`).
const boardLeftWith = new Map<string, string>();

/// Drawing tabs back on their board with text typed in Source that no write
/// has taken. None takes a session until a write of that text lands or the
/// tab takes another text as its saved one (`acquireSceneSession`).
const sourceTextUnwritten = new Set<string>();

/// End the hold a release's wait, or a release with no wait, left on `tab`'s
/// save for its push, with the line it left on the save line.
function liftReleaseHold(tab: FileTab): void {
  tab.unresolvedLivePush = false;
  if (tab.saveError === UNRESOLVED_LIVE_PUSH_REASON) tab.saveError = null;
}

/// The pane that holds tab `tabId`, whose autosave writes it.
function paneOfTab(tabId: string): string | null {
  for (const [paneId, node] of Object.entries(layout.nodes)) {
    if (node.kind === "leaf" && allPaneTabs(node).some((t) => t.id === tabId)) return paneId;
  }
  return null;
}

/// A drawing's board left for Source. The buffer it leaves with holds every
/// edit the board made, and its return tells text typed in Source by it.
export function sceneBoardLeft(tab: FileTab): void {
  if (isExcalidraw(tab.path)) boardLeftWith.set(tab.id, tab.content);
}

/// A drawing is back on its board from Source. Text typed there keeps every
/// element's version: a hand edit makes none. A session's first snapshot
/// would put each element that text changed back at the same version, an
/// equal version taking the authority's copy, and each it deleted, and the
/// tab would read saved with nothing said. So where the buffer holds text
/// past what the board left with and past its saved text, the tab takes no
/// session until a write of that text through the files route lands
/// (`acquireSceneSession`), and the write is asked for now. The server's
/// replace takes the text, each changed element at a version past its own,
/// and meets a write over another writer's change as the conflict, which is
/// asked. Where a release's wait for its push still runs and speaks for the
/// tab, its end asks for the write (`holdsSourceWrite`). A wait a session
/// took the tab from since asks for nothing at its end, so past one the
/// write is asked for now.
export function sceneBoardBack(tab: FileTab): void {
  const left = boardLeftWith.get(tab.id);
  boardLeftWith.delete(tab.id);
  if (!isExcalidraw(tab.path) || tab.content === tab.saved || tab.content === left) return;
  sourceTextUnwritten.add(tab.id);
  if (releasedAwaitingAnswer.get(tab.id)?.holdsSourceWrite() !== true) writeSourceText(tab.id);
}

/// Ask for the write of a drawing's text typed in Source, back on its board.
/// A push a release left in doubt does not hold it: the write names the
/// version the tab holds, which that push moved where it landed, so the
/// server meets it as the write conflict, and the person is asked.
function writeSourceText(tabId: string): void {
  const tab = liveFileTabById(tabId);
  const paneId = paneOfTab(tabId);
  if (tab === null || paneId === null) return;
  if (tab.unresolvedLivePush && liveRegistrySession(tabId) === undefined) liftReleaseHold(tab);
  scheduleAutosave(paneId, tabId);
}

/// Coalesced outbound state while a push is in flight: later local
/// deltas for the same element replace earlier ones (the canvas already
/// carries the newest version), appState replaces wholesale, files
/// accumulate.
type QueuedPush = {
  /// Only the push on the wire can be challenged. Its map by id cannot
  /// reproduce the exact elements or order of the original offer.
  wire?: string;
  /// Reload gave up this push while its answer was still on the way.
  tookDisk?: boolean;
  elements: Map<string, WireElement>;
  /// The appState the push sends: the scene's whole, since the authority
  /// replaces its own with a push's. A push still queued has it built again
  /// as it goes on the wire (`drainQueued`), over the authority's as it is
  /// then; until then this says only that the push sends one.
  appState: WireAppState | null;
  /// The keys of this window's appState claim the push carries, which its
  /// ack confirms. For a push on the wire they are in the appState it sent.
  /// For a queued one they are what the drain lays over the authority's
  /// appState: every offer that joined the queue added its keys, and none
  /// is dropped while the push waits unless a conflict resolution takes
  /// the disk or Restore replaces a board that adopted no live scene, which
  /// end the claim and empty the push's appState (`endAppStateClaim`), or a
  /// write of the tab's text covers them, or the ack of a push an earlier
  /// session of the life kept on its socket past its release confirms them
  /// (`retireAppStateClaimTo`), each by its own revision (`claimRevs`).
  claim: WireAppState | null;
  /// The revision each key of `claim` had as it joined the push. A queued
  /// push takes them as an offer joins it (`pushScene`): a retirement drops
  /// a key from it by that revision, whatever the session's claim holds of
  /// the key since. As the push goes on the wire (`sendPush`) they are taken
  /// again, as the change of each key its ack confirms: a key the session's
  /// claim holds at the value the push carries, with a revision on the
  /// record, takes that revision, a later one where it was picked again at
  /// that value, and every other key keeps the one it joined at, when it has
  /// one: one picked again at another value before the push went out, or one
  /// the claim lost meanwhile (its tab turned read only and back).
  claimRevs?: ReadonlyMap<string, number>;
  files: WireFiles | null;
  /// For a push queued behind the one on the wire, what the session's shadow
  /// held before the push folded its parts in: each element's copy, undefined
  /// where it held none, and the file ids it lacked. The authority has none
  /// of a queued push, so a scene kept while the push is dropped
  /// (`tookDisk`) takes these back.
  shadowed?: { elements: Map<string, WireElement | undefined>; files: Set<string> };
};

/// What a push claimed, so the wire payload and the coalesced one are one
/// type and the hand-back cannot cover one part of a claim and miss another.
function claimedPush(
  elements: WireElement[],
  appState: WireAppState | undefined,
  files: WireFiles | undefined,
  claim: WireAppState | null = null,
): QueuedPush {
  const byId = new Map<string, WireElement>();
  for (const el of elements) {
    const id = el.id;
    if (typeof id === "string") byId.set(id, el);
  }
  return { elements: byId, appState: appState ?? null, claim, files: files ?? null };
}

/// The authority's merge rule for one element (`stored_wins` in the server's
/// scene sessions, the library's reconcile without its guards for an element
/// being edited): the element it stores stays against an incoming one of a
/// lower version, and of the same version when its nonce is the lower. A
/// missing version or nonce reads as 0, as the authority reads it.
function storedElementWins(stored: WireElement, incoming: WireElement): boolean {
  const version = (el: WireElement) => (typeof el.version === "number" ? el.version : 0);
  const nonce = (el: WireElement) => (typeof el.versionNonce === "number" ? el.versionNonce : 0);
  if (version(stored) !== version(incoming)) return version(stored) > version(incoming);
  return nonce(stored) < nonce(incoming);
}

/// Whether the authority a snapshot comes from holds no file: it says it is
/// clean, with no conflict, and names no file time, as a chan-server session
/// does once its file went, which says `removed` after the answer that says
/// so.
function holdsNoFile(f: Extract<ServerFrame, { type: "snapshot" }>): boolean {
  return f.mtime_ns == null && !f.dirty && f.conflicted !== true;
}

export class SceneSession {
  readonly tabId: string;
  /// This session among every session made (`sessionsMade`): how its tab
  /// life's record names it.
  readonly serial = ++sessionsMade;
  /// The path the session holds its tab's board at. A follow that proves the
  /// board's file at a destination moves it there, with the tab, in one turn
  /// (`settleFollow`), so the host's acquire for the tab's new path finds
  /// this session and keeps it.
  path: string;
  /// The record of the tab life this session was made for.
  private readonly record: BoardRecord;
  /// The tab handed to the constructor. Read only through `tab`, which
  /// prefers the layout's current object of this session's life; this is
  /// the fallback for the window between the tab leaving the layout and
  /// this session being released, a tab reopened under its id meanwhile
  /// included.
  private readonly boundTab: FileTab;

  /// The tab of this session's life as the layout holds it, null once that
  /// life closed. A tab reopened under its id while this session lingers
  /// is another life: nothing this session holds or leaves at its end (its
  /// stop, a push left in doubt or not yet written, its marks) is of that
  /// tab, so none of it is written there by the tab's id.
  private get liveTab(): FileTab | null {
    return tabOfRecord(this.record);
  }

  /// The tab this session mirrors status onto and reads the scene from.
  /// A move replaces the tab object in the layout, so a session that
  /// kept its constructor argument would write to an object nothing
  /// renders or saves from, and the frozen mirror would tell the classic
  /// save path to stand down for a session that has stopped owning saves.
  private get tab(): FileTab {
    return this.liveTab ?? this.boundTab;
  }

  private status: DocSyncStatus = $state("connecting");
  private ws: WebSocket | null = $state.raw(null);
  private sawFrameOnSocket = false;
  /// What the current socket opted in with: the board's client id and the
  /// path it dialed. Null for a socket that opted in to nothing, and from
  /// the first snapshot of one an older server answered (`takesBoardEcho`).
  private optIn: { client: string; path: string } | null = null;
  /// The path the current socket dialed: the session's, or the target of the
  /// phase its board's follow is in.
  private dialedPath = "";
  /// The frames past the hello the current socket has brought: a move
  /// answered at Done is word of the move only as the first.
  private answersOnSocket = 0;
  /// Whether a snapshot on the current socket echoed the board's id at the
  /// path it dialed (`takesBoardEcho`), one held for the no-file rule's wait
  /// included, which leaves the socket with no snapshot taken.
  private echoedOnSocket = false;
  private closedByUs = false;
  private retryStopped = false;
  /// Whether the session stopped for its life's stop (`haltStopped`), as
  /// against a stop of its own (`stopRetrying`).
  private halted = false;
  private backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
  private reconnectAttempts = 0;
  private droppedAt = 0;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  /// Holds the first-frame timer, then the post-hello snapshot timer.
  private attachTimer: ReturnType<typeof setTimeout> | null = null;
  private releaseTimer: ReturnType<typeof setTimeout> | null = null;

  private binding: SceneCanvasBinding | null = $state.raw(null);
  /// Whether the canvas bound last has adopted this session's scene, at its
  /// bind's replay or at a snapshot applied since. One bound before the
  /// current socket's snapshot shows the buffer it seeded from until that
  /// snapshot lands: it holds nothing a peer made, so it has no authority to
  /// reach, while a key its user picks there is a claim like any other.
  private canvasAdopted = false;
  /// Whether a board bound to this session has adopted its scene, at any
  /// time. From then on the tab's buffer is a board's mirror of what the
  /// authority said, and what the session confirmed of this window's is in
  /// it. A session no board has adopted the scene of speaks for no buffer:
  /// its tab holds the text of its load.
  private boardAdopted = false;

  /// The scene replayed into a canvas that binds after the frames landed:
  /// snapshot and update frames, plus this window's own pushes, each with
  /// all three of its parts, taken when `pushScene` takes the push. A replay
  /// is an adopt, so a part this left out would be adopted over the push:
  /// the older value would go on the board and never be offered again. A
  /// discarded push leaves its parts here until the next snapshot replaces
  /// them. Claims released without a bound canvas are retained separately
  /// so a later bind can offer them after that snapshot. The appState held
  /// here is the authority's as last known: a snapshot's, an update's, and
  /// the one a push of this window's sent once that push is acked. The
  /// scene's appState, which a replay hands a canvas and a push sends, is
  /// that one with this window's claim laid over it (`sceneAppState`).
  private shadowElements = new Map<string, WireElement>();
  private shadowAppState: WireAppState = {};
  private shadowFiles: WireFiles = {};
  /// The scene version whose frame set the appState held above: the
  /// snapshot's, the update's or the ack's of the push that sent it, and
  /// null until the socket's snapshot is in.
  private shadowAppStateVersion: number | null = null;
  /// The appState keys a snapshot, an update or a read-only turn handed the
  /// board at this window's values, laid over the authority's own
  /// (`maskOverlay`). The board shows such a key at a value the authority
  /// may never take, until a retirement ends it (`reconcileRetiredOverlay`).
  private maskedAppStateKeys = new Set<string>();
  /// The scene version at whose frame the board is owed the scene's
  /// appState: a retirement ended a masked key while the appState held was
  /// older than the version the retirement is judged by, and left the hand
  /// to the frame of that version (`reconcileRetiredOverlay`). The first of
  /// these hands the board the scene's appState and clears it: an update at
  /// or past it while no appState of this window's is on the wire, whether
  /// or not the update names one (`onUpdate`); the ack at or past it of a
  /// push of this window's that carried an appState, its hand following the
  /// queue's turn; a snapshot while none is on the wire, whose replay lays
  /// the scene's appState (`onSnapshot`); a later retirement that hands at
  /// once from an appState held at or past it. It is cleared with no hand
  /// at a dial and at a socket's close (`dial`, `onSocketClosed`), save the
  /// close that ends a released session's wait for its push's answer, and
  /// where the appState claim ends (`endAppStateClaim`): at a resolution
  /// that takes the disk (`tookDisk`) and at Restore. Null with no hand
  /// owed.
  private owedAppStateVersion: number | null = null;
  /// The socket the last snapshot came on. Every dial answers with a
  /// snapshot taken when that socket attached, so until the current socket's
  /// own has landed, a push would be applied after it and handed back by it
  /// as never accepted, and a replay could hand the canvas a push a drop
  /// discarded. Both wait for it.
  private snapshotSocket: WebSocket | null = $state.raw(null);
  /// A socket's first snapshot from an authority that names no file time,
  /// kept while the session waits for the `removed` that follows such a
  /// snapshot, and the bound on that wait (`onSnapshot`).
  private noFileSnapshot: Extract<ServerFrame, { type: "snapshot" }> | null = null;
  private noFileTimer: ReturnType<typeof setTimeout> | null = null;
  /// The scene's frames that came on the socket after the snapshot kept
  /// above, in their order, held while the wait lasts (`onFrame`): they are
  /// taken after that snapshot once it is the socket's first. Where it never
  /// is, what their flushes and updates say of the file is read
  /// (`takeHeldFramesWord`): as the socket goes, the session ends or stops
  /// or the file went, and before a later snapshot on the socket takes the
  /// kept one's place, whose own word goes over theirs at once, or at its
  /// own bound where it is kept for its file in turn. Conflict and cursor
  /// frames among them are dropped. A write that lands meanwhile drops them
  /// all unread (`healAfterFallbackSave`).
  private noFileDeferred: ServerFrame[] = [];
  /// True from the promotion of the snapshot those frames are held behind
  /// until the last of them is taken over it (`onSnapshot`): a Save waiting
  /// on the board's flush is not answered and has the board offer nothing in
  /// between (`checkFlushWaiters`), only once over the last, and a flush
  /// error among them fails no Save (`onFlush`).
  private replayingHeldFrames = false;
  private get haveSnapshot(): boolean {
    return this.ws !== null && this.snapshotSocket === this.ws;
  }
  /// Authority-side dirty flag, tracked from snapshot/update/flush
  /// frames and from the ack of a push of this window's that changed the
  /// scene, so `flush()` can resolve immediately when there is nothing
  /// unflushed.
  private serverDirty = false;
  /// Whether the authority took a change the board did not make that the
  /// buffer may lack: another writer's update, or a snapshot that holds
  /// changes. The board reports a handed change at the render it schedules
  /// for a later task, and only then mirrors it into the buffer, so a board
  /// that leaves in between leaves a buffer without it, as it does an update
  /// held for a snapshot the session never took (`takeHeldFramesWord`), and
  /// a save naming the flush's file time would write over it (`destroy`). A
  /// clean flush or snapshot ends it, but for a flush read after such a held
  /// update: the board was never handed that update, so the buffer lacks it
  /// once the file holds it too, and that flush names no file time either
  /// (`onFlush`).
  private handedUnwritten = false;
  /// Whether a push of this window's changed the scene and the authority has
  /// not said the file holds it: set by the ack of a push that changed the
  /// scene, and by a dirty snapshot that settles a push left in doubt, which
  /// may be among what the authority holds unwritten. Only a flush or a
  /// snapshot that says the scene is written ends it, and another writer's
  /// change never sets it (`localUnflushed`).
  private ownPushUnflushed = $state(false);
  /// The highest version of each element the board has offered, the last
  /// appState it offered since it last took the authority's, and the file
  /// ids it has offered (`noteOffer`).
  private offeredVersions = new Map<string, number>();
  private offeredAppState: string | null = null;
  private offeredFiles = new Set<string>();
  /// Whether the authority held a disk conflict at the last snapshot this
  /// session took. Only a snapshot says so, and it is this session's word of
  /// the conflict where a resolution's answer says another
  /// (`takesResolution`).
  private shadowConflicted = false;
  /// The disk side that conflict holds, its file time and its name, as the
  /// snapshot that told it or a later conflict frame named it: its time null
  /// for a gone file; undefined where none named it (`diskConflictAt`).
  private conflictDisk: ConflictDisk | undefined = undefined;
  /// The server refused an attach for good: an error frame no redial changes,
  /// which answers no push of this session's. It attached the page to no
  /// session, so none of its is known to hold, or to be about to write, the
  /// scene this session heard it take (`settleMarkAtEnd`). A push refused for
  /// good is another matter: the session that refused it holds what it took
  /// before and writes it.
  private attachRefused = false;
  /// A rename is taking the tab from this session's path. The server writes
  /// what it took to the file at this path, which is not the file the tab
  /// goes with (`settleMarkAtEnd`).
  private leavingPath = false;
  /// The server closed this session (its `closed` frame): no session of its
  /// is left to write what it took (`settleMarkAtEnd`).
  private closedByServer = false;
  /// Whether this session has ended once, by a stop for good or a release.
  private ended = false;
  /// The wait a release at once made for the answer to this window's push
  /// on the wire, or for the flush of one acked before it
  /// (`awaitAnswerAfterRelease`): its bound, the tab's version and file time
  /// as the release left them, which alone an answer stamps over, whether the
  /// push is answered, whether the tab names the version its ack gave (by
  /// the answer, or by the session before the release), and whether another
  /// writer's change the buffer may lack is in the scene: one handed to the
  /// board before the release and not yet written, or a frame that came
  /// meanwhile. Also whether the socket's first snapshot, heard after the
  /// release, echoed the board's id and the path dialed (`echoed`), which
  /// answers the socket for a move on its way, with nothing of it taken;
  /// whether the tab's text the push was made over was written or replaced
  /// since (`forgetReleasedPush`); and whether a session took the tab since
  /// (`tabTaken`). For a push on the wire, the keys of the claim it carries
  /// with the revision each had as it went out, which its ack retires on the
  /// record (`retireAckedAppState`), and on the session of the life that took
  /// the claim since (`retireAckedClaim`). Null otherwise.
  private answerWait: {
    timer: ReturnType<typeof setTimeout>;
    version: number | null | undefined;
    mtimeNs: string | null | undefined;
    answered: boolean;
    stamped: boolean;
    heardOther: boolean;
    echoed: boolean;
    forgotten: boolean;
    superseded: boolean;
    claimRevs: ReadonlyMap<string, number> | null;
  } | null = null;
  /// The save error this session wrote: for a flush the server could not
  /// make, or for a save it refused for want of a board. A flush that lands
  /// clears it, and only it: an error the classic save wrote stays until a
  /// save of that path clears it.
  private flushError: string | null = null;

  private pushInFlight = $state(false);
  private pushOutcomeUnresolved = $state(false);
  /// Fallback-settle waiters receive a positive result only after all
  /// queued pushes are acknowledged.
  private pushSettleWaiters: {
    resolve: (outcome: PushSettlement) => void;
    timer: ReturnType<typeof setTimeout>;
  }[] = [];
  /// The push currently on the wire, in the same three parts the queued one
  /// has, so a drop, or the next socket's first snapshot, can hand all of it
  /// back to the canvas: whether the authority read it is not known. Cleared
  /// by the ack.
  private unacked: QueuedPush | null = null;
  private queued: QueuedPush | null = $state.raw(null);
  /// Whether a push of this session's was held for a resolution's request
  /// (`resolutionsOut`): one a canvas offered, which stays the canvas's, or
  /// the queued one at its turn, which stays queued. What was held goes when
  /// the last such request for the path is dealt with (`resolutionSettled`).
  private heldForResolution = false;
  /// The server said this session's file went while a move this page asked
  /// for, which captured the tab with this session holding its board, was
  /// taking the path away (`heldByOwnMoveWith`): the word of that move's own
  /// rename, which chan-server says before it answers the move, or its
  /// refusal as `removed` of a push it read after the move's write. The file
  /// is where the move put it and the answer takes the tab there, so nothing
  /// is marked and nothing the tab names is dropped (`fileWent`). Nothing more
  /// is sent here either, where a push would be refused, and the release of
  /// that move's entry with the tab still at this path has the server asked
  /// again (`ownMoveEnded`).
  private removedHeld = false;
  /// Elements and files released without a canvas survive until a new
  /// canvas can replay and offer them after the next socket's snapshot. A
  /// session starts with those its tab life's record holds, which an earlier
  /// session of the life put there when it was torn down.
  private unboundClaims: QueuedPush | null = $state.raw(null);
  /// The appState keys this window changed that no authority has confirmed,
  /// each with the value picked, and null with none. A canvas offers
  /// `pushScene` the keys its user changed, and they join the claim whether
  /// that push went on the wire, was queued behind one or was refused. An
  /// appState key has no version, so nothing but this claim can offer it
  /// again. The claim stands across a drop and a redial, and its keys are
  /// laid over the authority's appState in what a canvas is handed and in
  /// what a push sends: this window's value stands for each key it picked,
  /// over a peer's change of it made meanwhile, and a peer's value for every
  /// other key. It rides the next push the session takes and ends at the
  /// push-ok of the push that carried it, unless a key joined it since, or
  /// when the session stops retrying with no follow of its board's on
  /// (`stopRetrying`). A key an earlier session's push carried, not picked
  /// again since, ends at that push's ack on the socket kept past its
  /// release (`retireAckedClaim`), and a key a write of the tab's text
  /// covers ends at the write's answer (`retireCoveredClaims`). While it
  /// stands the tab reads unsaved.
  /// Each offer makes a new object, so a push tells the claim it carried
  /// from a later one by identity. A session starts with the claim its tab
  /// life's record holds, which an earlier session of the life put there
  /// when it was torn down.
  private appStateClaim: WireAppState | null = $state.raw(null);

  private cursors = new Map<number, ScenePeerCursor>();
  private cursorTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingCursor: { x: number; y: number; tool?: string; selected?: string[] } | null =
    null;

  private flushWaiters: {
    resolve: (ok: boolean) => void;
    timer: ReturnType<typeof setTimeout>;
  }[] = [];
  private disposeWake: (() => void) | null = null;
  private disposeTransportReplaced: (() => void) | null = null;
  /// Waits on the close reading (`whenSettled`), each answered at most once.
  private settleWaiters: SceneSettleWaiter[] = [];
  /// Above zero while a frame is being taken. The session between two of its
  /// steps is no state a wait may end on (a first snapshot is mirrored before
  /// the board offers what it holds), so the waits are read once the frame is
  /// done.
  private settleCheckDepth = 0;

  constructor(tab: FileTab) {
    this.tabId = tab.id;
    this.path = tab.path;
    this.boundTab = tab;
    this.record = boardRecordOf(tab);
    const loads = tabLoadOf(tab.id);
    if (this.record.loadSession === null || this.record.loadSession.loads !== loads) this.record.loadSession = { loads, serial: this.serial };
    this.appStateClaim = this.record.appStateClaim;
    this.record.appStateClaim = null;
    this.unboundClaims = this.record.unboundClaims;
    this.record.unboundClaims = null;
    // A follow of a tab that has left its address since, by a rename the
    // page followed, is of another file than this session's, and the save
    // line no longer says the file is moving.
    const follow = this.record.follow;
    if (follow !== null && (follow.from !== this.path || follow.renames !== renamesFollowed(this.tabId))) {
      this.record.follow = null;
      endFollowLine(this.tab);
    }
    this.mirror();
    this.disposeWake = installResumeWakeListeners(() => this.expediteReconnectAfterWake());
    this.disposeTransportReplaced = onMobileTransportReplaced(() =>
      this.recoverAfterTransportReplacement(),
    );
    if (this.record.stopped) this.haltStopped();
    else this.dial();
  }

  /// On generic wake, only expedite a socket already waiting in reconnect
  /// backoff; never close an OPEN, CONNECTING, or pre-snapshot scene socket.
  private expediteReconnectAfterWake(): void {
    if (this.closedByUs || this.retryStopped || serverSupportsSceneSync === false || clientDetached()) {
      return;
    }
    if (this.reconnectTimer === null || this.ws !== null) return;
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    this.dial();
  }

  /// The native core replaced a listener or tunnel backing this page. A socket
  /// that rode it, open, still dialing or carrying a stroke, may never hear
  /// the server again, so it is retired with its timers now and the session
  /// dials again, as a redial in backoff does at once. A push on the retired
  /// socket is left unanswered and nothing that socket says later reaches
  /// the session. The new socket's first snapshot reconciles before anything
  /// goes out again: what was on the wire or queued goes back to the board
  /// (`releaseUnaccepted`), which offers again only what that snapshot lacks,
  /// over the scene's appState as that snapshot holds it, a peer's change
  /// included (`replayToBinding`). A session with no socket and no redial
  /// waiting has nothing to retire. A released session that waits on its
  /// socket for its push's answer or flush ends that wait now, as at the
  /// socket's close: no answer is coming on it.
  private recoverAfterTransportReplacement(): void {
    if (this.answerWait !== null) {
      this.endAnswerWait();
      return;
    }
    if (this.closedByUs || this.retryStopped || serverSupportsSceneSync === false || clientDetached()) {
      return;
    }
    if (this.ws === null && this.reconnectTimer === null) return;
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    if (this.status === "attached") this.setStatus("reconnecting");
    this.dial();
  }

  // ---- public surface ------------------------------------------------------

  /// True while this session owns saves: the classic autosave/PUT path
  /// must stay quiet in these states (see `isDocAttached` in
  /// tabs.svelte.ts, which reads the mirrored `tab.doc`).
  ownsSaves(): boolean {
    return (
      this.status === "attached" ||
      this.status === "connecting" ||
      this.status === "reconnecting"
    );
  }

  /// Whether the bound board holds this session's scene and its authority
  /// can still be reached: the board has adopted a snapshot of the session,
  /// and the session has not been released and has not stopped retrying, as
  /// it does when the server lacks scene sync, closes the session for good
  /// or answers a permanent error. A degraded session that keeps redialing
  /// has one. A board that has adopted nothing has none: before any frame,
  /// after a frame that is no snapshot (the hello a server opens the socket
  /// with, an error it sends before it closes the socket), and when it bound
  /// before its socket's snapshot, it holds the buffer's scene and nothing a
  /// peer made.
  reachesAuthority(): boolean {
    return this.canvasAdopted && !this.closedByUs && !this.retryStopped;
  }

  /// The tab turned read only, which its host reports. A read-only tab
  /// pushes nothing, so no ack can end an appState claim it holds, and while
  /// the claim stood, a peer's value for its keys would stay off the board
  /// and the tab would read unsaved for as long as read mode lasts. The
  /// claim is dropped, and a board that shows it takes the scene's appState
  /// without it. A key that a push on the wire or queued carries is still
  /// in that appState and stays on the board: its push goes out whatever
  /// the tab's mode, and the authority then holds the key. Until then the
  /// board shows a queued push's key at this window's value over the
  /// authority's (`maskOverlay`), so a write's answer that drops the key
  /// from that push hands the board the authority's value
  /// (`reconcileRetiredOverlay`).
  tabTurnedReadOnly(): void {
    if (this.appStateClaim === null || !this.isReadOnlyAttach()) return;
    this.narrowAppStateClaim(null);
    if (this.canvasAdopted) {
      this.binding?.applyUpdate({ elements: [], appState: this.sceneAppState() });
      this.maskOverlay();
    }
  }

  /// A conflict resolution can take the disk without loading a new tab
  /// (`tookDisk`); Restore can replace a board that adopted no live scene.
  /// Either drops appState choices made on the scene the tab leaves: its
  /// claim ends and a push still queued sends no appState. A push on the
  /// wire is the authority's to answer.
  endAppStateClaim(): void {
    this.narrowAppStateClaim(null);
    this.maskedAppStateKeys.clear();
    this.owedAppStateVersion = null;
    if (this.queued !== null) {
      this.queued.appState = null;
      this.queued.claim = null;
    }
  }

  /// The answer of a disk conflict's resolution reached the tab, having kept
  /// the text `took` names. True where this session takes it for the tab, and
  /// the classic adoption then replaces nothing.
  ///
  /// The answer says what the server held when it resolved, and it can reach
  /// the page after frames the server sent later: a stroke it took since, of
  /// this window's or another's, or another conflict with the disk, at the
  /// very version the answer names. Where a board has adopted this session's
  /// scene and the session holds the tab's saves, the tab's buffer is that
  /// board's mirror of the session's frames, so an Overwrite's answer, which
  /// kept the server's own scene, replaces nothing of it: the scene, the
  /// version and the file's time stay the ones the frames named, and the
  /// tab's conflict with the disk is the last snapshot's word, which the
  /// snapshot the authority sends every attachment after an Overwrite ends.
  /// The unsaved mark is left to the flush that follows the Overwrite's
  /// write, as after any write.
  ///
  /// A session no board has adopted the scene of, one that has heard nothing
  /// among them, has no word of its own for the buffer, and one that has
  /// stopped owning the saves has left the tab to the classic path: the
  /// classic adoption stands for both. It stands for a Reload's answer too.
  /// A board can hold strokes no authority took, which no frame removes, so
  /// the answer's scene goes into the tab's buffer and the board is seeded
  /// again from it; and a Reload that changes the scene sends an update and
  /// no snapshot, so only the answer says its conflict is over.
  takesResolution(took: ResolutionTook): boolean {
    if (took !== "server" || !this.boardAdopted || !this.ownsSaves()) return false;
    this.tab.diskConflicted = this.shadowConflicted;
    return true;
  }

  /// The disk side the conflict this session heard holds, its time and its
  /// name, while it holds one: what an Overwrite decides over, which the
  /// server refuses where its conflict holds another side by then, or the
  /// file is another. Its time is null over a gone file; undefined with no
  /// conflict, or one no frame named a side for, where a read's word stands
  /// instead (`conflictDiskOf`).
  diskConflictAt(): ConflictDisk | undefined {
    return this.shadowConflicted ? this.conflictDisk : undefined;
  }

  /// A read of the path named the disk side the server's conflict holds
  /// now. The read can be ahead of the frame that tells the session of a
  /// side the conflict took in, so the freshest word, a frame's or a read's,
  /// is what an Overwrite decides over, as for a document's session.
  heardConflictDisk(disk: ConflictDisk): void {
    this.conflictDisk = disk;
  }

  /// True when the session is degraded specifically by a CONNECTION-class
  /// outage that is still retrying: the socket is down and the redial is
  /// live. The save path suppresses the classic PUT, which would hit the
  /// same unreachable server. False once the socket is open again, and for
  /// every stop for good.
  isOutagePaused(): boolean {
    if (this.retryStopped || this.closedByUs) return false;
    if (this.status !== "degraded") return false;
    return !(this.ws !== null && this.ws.readyState === WebSocket.OPEN);
  }

  /// True while the authority holds scene state the DISK does not: deltas
  /// the canvas has not handed over, a push on the wire, a coalesced push
  /// waiting behind it, an appState claim no authority has confirmed, or an
  /// authority that has taken changes it has not flushed. The force-reload
  /// prompt keys on this, because for an
  /// attached canvas `content === saved` only means the authority took
  /// the elements, never that they reached the file.
  ///
  /// It over-reports for a degraded session: the deltas the canvas still
  /// holds are the bytes the classic PUT already wrote, so the prompt warns
  /// about a tab that is fully on disk. That is the safe direction for a
  /// prompt that guards a discard, and the alternative reads the save path
  /// from here to learn which of the two wrote last.
  hasUnflushedState(): boolean {
    if (this.serverDirty || this.pushOutcomeUnresolved || !this.nothingClaimed()) return true;
    return this.binding?.hasPendingLocal() ?? false;
  }

  /// True while this window holds a change of the scene that no file is
  /// known to hold: a push on the wire or in doubt, one queued, a claim or
  /// a canvas-less hand-back no authority has confirmed, a push of its own
  /// that changed the scene and has not been flushed, or a change the board
  /// has not offered. Unlike `hasUnflushedState`, another writer's unwritten
  /// change alone answers false.
  ///
  /// The board's own term is asked only of an attached session with this
  /// socket's snapshot. Before that snapshot the board has noted nothing of
  /// the authority's, so its whole scene reads as its own, and a degraded
  /// session's classic saves move no mark the board reads; a change of the
  /// person's there is in the buffer once the board mirrors it.
  ///
  /// Every term is reactive but the board's, which reads the library's
  /// scene: a change there reaches the tab's buffer at the board's next
  /// mirror, and leaves this term through a push or a snapshot, which move
  /// the reactive ones.
  localUnflushed(): boolean {
    if (this.pushInFlight || this.pushOutcomeUnresolved || !this.nothingClaimed()) return true;
    if (this.ownPushUnflushed) return true;
    if (!this.haveSnapshot || this.status !== "attached") return false;
    return this.binding?.hasPendingLocal() ?? false;
  }

  /// The authority said it holds nothing unwritten: no push of this window's
  /// is left out of the file, this session's or one an earlier session of
  /// the tab left (`unflushedAfterRelease`).
  private endOwnPushUnflushed(): void {
    this.ownPushUnflushed = false;
    unflushedAfterRelease.delete(this.tabId);
  }

  /// What a close reads of this session (`SceneCloseReading`): the terms
  /// `localUnflushed` answers from, one by one, the tab's marks its frames
  /// end, with the tab's released wait and the push an ended session handed
  /// on. A released session speaks for its tab only through those two, as
  /// the tab's own answer reads it: its wait while that speaks for the tab,
  /// then what its end handed on.
  closeReading(): SceneCloseReading {
    const live = !this.closedByUs;
    const pushInFlight = live && this.pushInFlight;
    const unresolved = live && (this.pushOutcomeUnresolved || this.tab.unresolvedLivePush === true);
    const unsavedMark = live && this.tab.unresolvedLiveSave === true;
    const queued = live && this.queued !== null;
    const unboundClaims = live && this.unboundClaims !== null;
    const appStateClaim = live && this.appStateClaim !== null;
    const ownPushUnflushed = live && this.ownPushUnflushed;
    const pendingCanvas = live && this.haveSnapshot && this.status === "attached" &&
      (this.binding?.hasPendingLocal() ?? false);
    const releasedAnswerWait = releasedAwaitingAnswer.get(this.tabId)?.waitProtectsTab() === true;
    const unflushedHandoff = unflushedAfterRelease.has(this.tabId);
    return {
      pushInFlight,
      unresolved,
      unsavedMark,
      queued,
      unboundClaims,
      appStateClaim,
      ownPushUnflushed,
      pendingCanvas,
      releasedAnswerWait,
      unflushedHandoff,
      atRisk: pushInFlight || unresolved || unsavedMark || queued || unboundClaims || appStateClaim ||
        ownPushUnflushed || pendingCanvas || releasedAnswerWait || unflushedHandoff,
    };
  }

  /// The answer to a wait on the close reading where none needs to wait:
  /// "settled" with nothing left at risk, "down" with no socket up or
  /// dialing to bring an answer (a redial waiting out its backoff, a session
  /// that stopped, or one released with no wait for its push), and null while
  /// an answer can still come. A released session whose wait has ended hears
  /// nothing more, and its reading no longer covers the tab's mark of a push
  /// left in doubt: it is settled only where that mark is down too.
  settledNow(): "settled" | "down" | null {
    const atRisk = this.closeReading().atRisk;
    if (this.closedByUs && this.answerWait === null) {
      const pushInDoubt = liveFileTabById(this.tabId)?.unresolvedLivePush === true;
      return atRisk || pushInDoubt ? "down" : "settled";
    }
    if (!atRisk) return "settled";
    if (this.retryStopped || this.ws === null) return "down";
    return null;
  }

  /// Wait until the close reading has nothing at risk, the transport is
  /// down, the absolute `deadline` (epoch milliseconds) passes, or `signal`
  /// aborts. The reading is taken again at every frame, settlement, socket
  /// loss and replacement. Where `settledNow` answers, or the deadline or the
  /// signal has passed already, the promise is resolved with no timer set;
  /// otherwise its timer and listener go with its answer. A save's `flush`
  /// is another wait and keeps its own meaning.
  whenSettled(deadline: number, signal?: AbortSignal): Promise<SceneSettleOutcome> {
    const now = this.settledNow();
    if (now !== null) return Promise.resolve(now);
    if (signal?.aborted === true) return Promise.resolve("aborted");
    const left = deadline - Date.now();
    if (left <= 0) return Promise.resolve("deadline");
    return new Promise<SceneSettleOutcome>((resolve) => {
      const onAbort = () => waiter.finish("aborted");
      const timer = setTimeout(() => waiter.finish("deadline"), left);
      const waiter: SceneSettleWaiter = {
        finish: (outcome) => {
          const i = this.settleWaiters.indexOf(waiter);
          if (i === -1) return;
          this.settleWaiters.splice(i, 1);
          clearTimeout(timer);
          signal?.removeEventListener("abort", onAbort);
          resolve(outcome);
        },
      };
      this.settleWaiters.push(waiter);
      signal?.addEventListener("abort", onAbort, { once: true });
    });
  }

  /// Answer every wait on the close reading that can be answered now.
  private checkSettleWaiters(): void {
    if (this.settleWaiters.length === 0 || this.settleCheckDepth > 0) return;
    const outcome = this.settledNow();
    if (outcome === null) return;
    for (const w of [...this.settleWaiters]) w.finish(outcome);
  }

  /// The tab's text this released session's push was made over is written
  /// or replaced (`forgetReleasedPush`): its wait protects nothing from
  /// here, and an answer that comes later leaves nothing of the push
  /// unwritten for the tab.
  forgetOwnPush(): void {
    this.ownPushUnflushed = false;
    if (this.answerWait !== null) this.answerWait.forgotten = true;
  }

  /// A session took this released session's tab: its first snapshot judges
  /// the push, and this wait speaks for the tab no more, nor once that
  /// session has gone in its turn (`speaksForTab`).
  tabTaken(): void {
    if (this.answerWait !== null) this.answerWait.superseded = true;
  }

  /// Whether this released session's wait protects its tab: it speaks for
  /// the tab, and the text its push was made over is still the tab's.
  waitProtectsTab(): boolean {
    return this.answerWait !== null && !this.answerWait.forgotten && this.speaksForTab();
  }

  /// Whether the write of text typed in Source, with the tab back on its
  /// board, waits for this released session's wait: only a wait that still
  /// speaks for the tab asks for the write at its end (`endAnswerWait`).
  /// One a session took the tab from since asks for nothing when it ends,
  /// so the write is asked for at once (`sceneBoardBack`).
  holdsSourceWrite(): boolean {
    return this.speaksForTab();
  }

  /// A save over the files route, or a resolution's answer, landed for the
  /// tab. The file then holds the tab's buffer, which carries the changes of
  /// this window's pushes, made by the board and mirrored into it, or the
  /// authority's scene, which took them: a push of its own not known written
  /// ends here, so neither the close reading nor a release keeps the tab at
  /// risk for it. A session that stopped retrying hears no flush or snapshot
  /// that would end it otherwise.
  filesRouteSaved(): void {
    this.endOwnPushUnflushed();
  }

  /// A classic PUT for this tab just landed on disk while the session was
  /// degraded with its channel still up. The authority's scene is now
  /// behind the file, so promoting on the snapshot it already has would
  /// re-adopt stale elements: redial instead, and the fresh snapshot both
  /// heals the status and replays whatever is still only local. Sessions
  /// degraded by a socket-down outage keep their own retry loop, and a
  /// permanently stopped one stays stopped.
  ///
  /// A first snapshot held for its file (`onSnapshot`), and the frames held
  /// behind it, are older than the write: taken at the wait's bound, or read
  /// as the socket goes (`takeHeldFramesWord`), they would put their file
  /// time, version, mark or line over the write's. So a write that lands
  /// while they are held, a resolution's answer to a session that is not
  /// degraded included, drops the frames unread, and the board takes what
  /// they changed from the next snapshot: the session lets the held
  /// snapshot go and dials again for it, or, on a socket the server is
  /// closing, lets it go and leaves the dial to the close.
  healAfterFallbackSave(): void {
    if (this.retryStopped || this.closedByUs) return;
    if (this.status !== "degraded" && this.noFileSnapshot === null) return;
    // A socket that is not open is not dialed over. One the server is
    // closing still holds the snapshot and the frames, and its close would
    // read the frames over the write's word (`onSocketClosed`): the wait ends
    // now, and the next socket's snapshot hands the board what they changed.
    if (this.ws === null || this.ws.readyState !== WebSocket.OPEN) {
      this.endNoFileWait();
      return;
    }
    this.endNoFileWait();
    if (this.status === "degraded") this.setStatus("reconnecting");
    this.dial();
  }

  peers(): number {
    const self = sessionWindowId();
    const windows = new Set<string>();
    for (const c of this.cursors.values()) {
      if (c.w !== self) windows.add(c.w);
    }
    return windows.size;
  }

  /// Snapshot of the peer cursor cache (for the collaborators layer).
  peerCursorSnapshot(): ReadonlyMap<number, ScenePeerCursor> {
    return this.cursors;
  }

  /// Attach the canvas half. Replays the current authority shadow so a
  /// canvas that mounted after the snapshot landed still converges, then
  /// asks for pending local deltas (offline edits push as soon as the
  /// channel is up). Before the current socket's snapshot there is nothing
  /// to replay: that snapshot reaches the canvas when it lands.
  bindCanvas(binding: SceneCanvasBinding): void {
    if (this.releaseTimer !== null) this.retain();
    this.binding = binding;
    this.canvasAdopted = false;
    this.retireUnboundRefusal();
    if (this.haveSnapshot) {
      const recoveringClaims = this.unboundClaims !== null;
      this.replayToBinding(binding, [...this.shadowElements.values()], this.sceneAppState(), this.shadowFiles);
      // A save may have degraded the session while no canvas existed. The
      // current socket's snapshot is already authoritative, so the rebound
      // canvas can resume its push after the replay.
      if (recoveringClaims) this.promoteIfChannelUp();
      binding.flushPendingLocal();
      this.finishDeferredReplay();
      this.offerAppStateClaim();
    }
  }

  unbindCanvas(binding: SceneCanvasBinding): void {
    if (this.binding !== binding) return;
    this.binding = null;
    this.clearCursorTimer();
    this.pendingCursor = null;
  }

  /// Outbound push entry for the binding. Coalesces while a push is in
  /// flight; the ack pump drains the queue.
  ///
  /// Returns whether the authority has these deltas or will: false means
  /// nothing was taken and the caller still owns the change, so a canvas
  /// that marks its elements as broadcast must do so only on true. A
  /// coalesced push IS taken, which is why the in-flight branch answers
  /// true. After the next snapshot the binding pushes the elements and files
  /// that stayed local.
  ///
  /// `appState` is the exception. It holds the keys this window changed,
  /// and the session keeps them as this window's claim from this call on,
  /// whether or not it takes the push, so the caller marks them as handed
  /// over on either answer. That holds for a canvas bound before the first
  /// snapshot or between two sockets too: a canvas offers only the keys its
  /// user changed against what it seeded with, so the claim is a pick, laid
  /// over the snapshot when it lands and pushed after it. Two sessions keep
  /// none: one that has stopped retrying, or whose tab is read only, has no
  /// authority to confirm a claim. A push the session takes carries the
  /// claim when none on the wire or queued does.
  pushScene(elements: WireElement[], appState?: WireAppState, files?: WireFiles): boolean {
    this.noteOffer(elements, appState, files);
    if (appState !== undefined && this.keepsAppStateClaim()) {
      this.appStateClaim = { ...this.appStateClaim, ...appState };
      // Each key offered changed now, whatever reaches the record later.
      stampClaims(this.record, "appState", Object.keys(appState));
    }
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN || !this.haveSnapshot) {
      return false;
    }
    // Single-writer discipline: a degraded tab's saves belong to the
    // classic PUT path, so this must not keep pushing on a still-open
    // socket. The same edit travelling both channels is the duplicated
    // element and stale-token recipe. Healing back to `attached` re-opens
    // it, and the snapshot that heals also replays what stayed local.
    if (this.status === "degraded" || this.status === "off") return false;
    if (this.isReadOnlyAttach()) return false;
    // The session said its file went as the page's own move took the path
    // away: it takes no push, and the board keeps what it offers for the
    // session at the path the move takes the tab to.
    if (this.removedHeld) return false;
    // A resolution's request for this path is on its way to the server. The
    // elements and files stay the caller's, as for any push not taken, and
    // an offered appState is this window's claim already.
    if (resolutionsOut.has(this.path)) {
      this.heldForResolution = true;
      return false;
    }
    // The authority replaces its appState with a push's, so a push that
    // offers keys, or takes along a claim no push carries yet, sends the
    // scene's whole appState with them laid over it.
    const sent =
      appState !== undefined || this.uncarriedAppStateClaim() !== null
        ? { ...this.sceneAppState(), ...appState }
        : undefined;
    const q = this.pushInFlight ? (this.queued ?? claimedPush([], undefined, undefined)) : null;
    if (q !== null) this.noteShadowed(q, elements, files);
    for (const el of elements) this.foldIntoShadow(el);
    if (files !== undefined) this.shadowFiles = { ...this.shadowFiles, ...files };
    if (q !== null) {
      for (const el of elements) {
        const id = el.id;
        if (typeof id === "string") q.elements.set(id, el);
      }
      if (sent !== undefined) {
        q.appState = sent;
        // An offer that joins a queued push adds to the keys that push
        // carries and drops none (`rejoinPushClaim`). The two are one object
        // again, so the push's ack ends the claim.
        this.rejoinPushClaim(q);
        q.claim = this.appStateClaim;
        // Each key the push carries now, at the revision it has now: what a
        // retirement drops it by, however the claim changes later.
        const revs = new Map<string, number>();
        for (const key of Object.keys(q.claim ?? {})) {
          const rev = this.record.claimRevs.appState.get(key);
          if (rev !== undefined) revs.set(key, rev);
        }
        q.claimRevs = revs;
      }
      if (files !== undefined) q.files = { ...(q.files ?? {}), ...files };
      this.queued = q;
      return true;
    }
    this.sendPush(claimedPush(elements, sent, files, sent !== undefined ? this.appStateClaim : null), elements);
    return true;
  }

  /// Each key of the claim `push` carries that this window's claim lost
  /// meanwhile (its tab turned read only and back) is still on the board
  /// and still this push's to send, and joins the claim again now; a key the
  /// claim holds keeps the claim's value, the newer. Such a key rejoins at
  /// the revision it joined the push at: it was not picked again, so a
  /// write of the tab's text sent since still covers it, and only a pick
  /// after that write went out earns a later one. A key with no revision
  /// kept in the push is stamped now. The claim is a new object even when
  /// nothing rejoins: the ack of a push on the wire ends the claim by
  /// identity, which only a push that carries this claim may do.
  private rejoinPushClaim(push: QueuedPush | null): void {
    if (push === null || push.claim === null) return;
    const rejoined = Object.keys(push.claim).filter((key) => this.appStateClaim === null || !(key in this.appStateClaim));
    this.appStateClaim = { ...push.claim, ...this.appStateClaim };
    const unstamped: string[] = [];
    for (const key of rejoined) {
      const rev = push.claimRevs?.get(key);
      if (rev !== undefined) this.record.claimRevs.appState.set(key, rev);
      else unstamped.push(key);
    }
    stampClaims(this.record, "appState", unstamped);
  }

  /// The board put a change in its tab's buffer without offering it
  /// (`holdPendingEdits`), and its serialize timer will offer the same
  /// parts to `pushScene` later. Those parts are counted now as that offer
  /// would count them, so the offer finds them noted and counts nothing;
  /// nothing is claimed, folded into the scene or sent.
  noteHeldOffer(elements: WireElement[], appState: WireAppState | undefined, files: WireFiles | undefined): void {
    this.noteOffer(elements, appState, files);
  }

  /// The canvas has mirrored its board into the tab's buffer. A mirror that
  /// follows a peer's edit or an ack carries nothing of this window's that
  /// the authority has not acknowledged, and no push-ok comes for it; one
  /// that carries a local change finds that change pending or on the wire
  /// and leaves the mark to its push-ok. Only an attached session owns the
  /// mark: a degraded one's buffer is the classic save's, and a connecting
  /// or reconnecting one has no snapshot of this socket yet.
  bufferMirrored(): void {
    if (this.status !== "attached") return;
    this.confirmSaved();
    // A clean fresh snapshot can settle an old push without a later flush.
    if (!this.serverDirty && !this.pushOutcomeUnresolved && this.allLocalConfirmed() &&
        this.tab.content === this.tab.saved) {
      clearUnresolvedLiveSave(this.tab);
    }
    // The board's mirror can end the tab's marks with no frame behind it.
    this.checkSettleWaiters();
  }

  /// Outbound presence: trailing-edge throttle on pointer moves.
  sendCursor(x: number, y: number, tool?: string, selected?: string[]): void {
    if (this.isReadOnlyAttach()) return;
    this.pendingCursor = { x, y, tool, selected };
    if (this.cursorTimer !== null) return;
    this.cursorTimer = setTimeout(() => {
      this.cursorTimer = null;
      const c = this.pendingCursor;
      this.pendingCursor = null;
      if (!c) return;
      this.send({
        type: "cursor",
        x: c.x,
        y: c.y,
        ...(c.tool !== undefined ? { tool: c.tool } : {}),
        ...(c.selected !== undefined ? { selected: c.selected } : {}),
      });
    }, SCENE_CURSOR_THROTTLE_MS);
  }

  /// Save-funnel entry: ensure every local change is confirmed by the
  /// authority and the authority has flushed to disk. A timeout or flush
  /// error degrades the session; fallback still needs a settled push.
  flush(timeoutMs: number = SCENE_FLUSH_TIMEOUT_MS): Promise<boolean> {
    if (!this.ownsSaves()) return Promise.resolve(false);
    this.binding?.flushPendingLocal();
    return new Promise<boolean>((resolve) => {
      const waiter = {
        resolve,
        timer: setTimeout(() => {
          this.flushWaiters = this.flushWaiters.filter((w) => w !== waiter);
          resolve(false);
        }, timeoutMs),
      };
      this.flushWaiters.push(waiter);
      this.checkFlushWaiters();
    });
  }

  /// Drop to the classic autosave + CAS path. The last `flush` frame's
  /// mtime token is already stamped on the tab. Background reconnects
  /// continue; success returns the session to `attached`.
  degrade(): void {
    if (this.status === "degraded" || this.status === "off") return;
    this.setStatus("degraded");
  }

  /// Whether a save the authority has not answered must leave the file alone,
  /// saying so on the tab's save line when a flush's own error has not.
  ///
  /// With no canvas bound, nothing mirrors a board into the tab's buffer: a
  /// drawing tab restored and never shown, or a board whose library never
  /// reported its init, holds the text of its load. The session goes on
  /// stamping the authority's version and flush mtime on the tab all the
  /// same, so a classic write of that buffer would pass the server's check,
  /// and its replace deletes every element the text lacks, a peer's later
  /// edit among them. That is so in every state of the session, so the save
  /// writes nothing whether or not the session owns saves: one that does is
  /// asked again by the next save, and one that is degraded or off answers
  /// the same until a board binds or the session is released.
  ///
  /// A push of this window's with no known outcome is not this case: a
  /// canvas made it, and the settle wait and its withheld fallback own it.
  ///
  /// Only a registered session is asked: a released one speaks for no tab.
  refusesFallback(): boolean {
    if (this.binding !== null || this.pushOutcomeUnresolved) return false;
    if (this.flushError === null) {
      this.flushError = UNBOUND_FALLBACK_REASON;
      this.tab.saveError = this.flushError;
    }
    return true;
  }

  /// Take the unbound refusal's reason off the save line once it has stopped
  /// being true: a board has bound, the authority says the file holds the
  /// scene, or this session is no longer the tab's. A flush frame retires it
  /// as it does a flush's own error.
  private retireUnboundRefusal(): void {
    if (this.flushError !== UNBOUND_FALLBACK_REASON) return;
    if (this.tab.saveError === this.flushError) this.tab.saveError = null;
    this.flushError = null;
  }

  /// A bounded wait cannot turn silence or socket closure into an ack.
  awaitPushSettled(timeoutMs: number = SCENE_FALLBACK_SETTLE_MS): Promise<PushSettlement> {
    if (!this.pushOutcomeUnresolved) return Promise.resolve("settled");
    if (!this.pushInFlight) return Promise.resolve("unresolved");
    return new Promise<PushSettlement>((resolve) => {
      const waiter = {
        resolve,
        timer: setTimeout(() => {
          this.pushSettleWaiters = this.pushSettleWaiters.filter(
            (w) => w !== waiter,
          );
          resolve("unresolved");
        }, timeoutMs),
      };
      this.pushSettleWaiters.push(waiter);
    });
  }

  /// Recheck after the wait's microtask: an ack, redial or new push can
  /// change ownership between the timer firing and the delegate resuming.
  fallbackSettlement(): PushSettlement {
    return this.pushOutcomeUnresolved || this.ownsSaves() ? "unresolved" : "settled";
  }

  /// Only an ack permits fallback. A lost socket or a new sync epoch
  /// releases the bounded wait without claiming that old push settled.
  private clearPushInFlight(outcome: PushSettlement): void {
    this.pushInFlight = false;
    if (outcome === "settled") {
      this.pushOutcomeUnresolved = false;
      this.tab.unresolvedLivePush = false;
    } else if (this.pushOutcomeUnresolved) {
      withholdUnresolvedLiveSave(this.tab);
    }
    for (const w of this.pushSettleWaiters.splice(0)) {
      clearTimeout(w.timer);
      w.resolve(outcome);
    }
  }

  /// Tear the session down. `linger` keeps the socket + shadow alive for
  /// SCENE_RELEASE_LINGER_MS so a canvas remount (cross-pane move) can
  /// re-acquire; an immediate release (tab close, rename rekey, file
  /// discard) detaches now, which also tells the server to flush
  /// promptly. A release made while the tab loads hands what the session
  /// claims to the record as any release does: the load's install puts the
  /// file in the place of the buffer the claims were picked on and retires
  /// them there (`bufferReplaced`), while a load that installs nothing (a
  /// refusal, a stale or failed read, a missing file with the text kept)
  /// leaves them for the life's next session, since only the person's choice
  /// of the file's text gives them up.
  /// `leavingPath` says a rename is taking the tab from this session's path.
  /// `untilAnswered`, at a release at once of a board that leaves for
  /// Source, keeps the socket of a push on the wire for its answer, or of a
  /// push acked and not yet written for its flush (`awaitAnswerAfterRelease`).
  release(opts?: { immediate?: boolean; leavingPath?: boolean; untilAnswered?: boolean }): void {
    if (opts?.leavingPath) this.leavingPath = true;
    if (opts?.immediate) {
      this.destroy(opts.untilAnswered === true);
      return;
    }
    if (this.releaseTimer !== null) return;
    this.releaseTimer = setTimeout(() => this.destroy(), SCENE_RELEASE_LINGER_MS);
  }

  /// Cancel a pending lingered release (the tab re-acquired).
  retain(): void {
    if (this.releaseTimer !== null) {
      clearTimeout(this.releaseTimer);
      this.releaseTimer = null;
    }
  }

  /// The person chose the file's text over a stop of this session's life
  /// (`bufferEnded`), which lets the session go at once next. The stop
  /// closed the socket a push of this session's was left in doubt on, so no
  /// answer can come, and the text chosen decides it: the file holds the
  /// push, or the person gave it up. Its outcome is known from here, and
  /// neither a close nor this session's release holds the tab's save for it.
  settleStoppedPush(): void {
    this.clearPushInFlight("settled");
  }

  // ---- outbound plumbing ---------------------------------------------------

  private isReadOnlyAttach(): boolean {
    return this.tab.readMode || !this.tab.fsWritable;
  }

  /// Return unacknowledged elements and files to the canvas, or retain them
  /// until one binds. The authority may have read the wire payload; socket
  /// closure does not establish its outcome. Called at close and at the next
  /// socket's first snapshot. The appState of a discarded push stays this
  /// window's claim.
  ///
  /// With no board bound, a push on the wire that a Reload gave up
  /// (`tookDisk`) is retained as nothing: its parts are of the scene the
  /// person gave up, and as claims they would pass to the life's next
  /// session through the record and be offered over the disk's scene. A
  /// bound board only drops its marks of them, and offers again only what it
  /// still holds.
  private releaseUnaccepted(): void {
    const wire = this.unacked;
    const queued = this.queued;
    this.unacked = null;
    // The keys of this window's claim that the pushes carry stay on the
    // board and are offered again: a key the claim lost meanwhile (its tab
    // turned read only and back) joins it again, the queued push's before
    // the wire's so the newer value wins. A tab still read only takes no
    // claim back, nor does a session whose claim ended as it stopped
    // retrying with no follow (`stopRetrying`), and a push on the wire a
    // Reload gave up carries the scene the person gave up.
    if (!this.isReadOnlyAttach() && (!this.retryStopped || this.halted || this.record.follow !== null)) {
      this.rejoinPushClaim(queued);
      if (wire?.tookDisk !== true) this.rejoinPushClaim(wire);
    }
    const kept = this.binding === null && wire?.tookDisk === true ? null : wire;
    const elements = [
      ...(kept?.elements.values() ?? []),
      ...(queued?.elements.values() ?? []),
    ];
    const files =
      kept?.files !== null && kept?.files !== undefined
        ? { ...kept.files, ...(queued?.files ?? {}) }
        : (queued?.files ?? undefined);
    if (elements.length === 0 && files === undefined) return;
    if (this.binding) {
      this.binding.forgetBroadcast(elements, files);
    } else {
      const claims = this.unboundClaims ?? claimedPush([], undefined, undefined);
      const ids: string[] = [];
      for (const el of elements) {
        if (typeof el.id !== "string") continue;
        claims.elements.set(el.id, el);
        ids.push(el.id);
      }
      if (files !== undefined) claims.files = { ...(claims.files ?? {}), ...files };
      this.unboundClaims = claims;
      // They join the claims the life holds with no board to offer them.
      stampClaims(this.record, "elements", ids);
      stampClaims(this.record, "files", Object.keys(files ?? {}));
    }
  }

  private replayToBinding(
    binding: SceneCanvasBinding,
    elements: WireElement[],
    appState: WireAppState | undefined,
    files: WireFiles,
  ): void {
    const claims = this.unboundClaims;
    // The board takes this appState in place of its own (`noteOffer`).
    if (appState !== undefined) this.offeredAppState = null;
    // The canvas counts as having adopted once the apply has run.
    if (claims === null) {
      binding.applySnapshot(elements, appState, files);
      this.canvasAdopted = this.boardAdopted = true;
      binding.collaboratorsChanged();
      return;
    }
    const replayElements = new Map(elements.map((el) => [el.id as string, el]));
    const replayFiles = { ...files };
    const pendingElements: WireElement[] = [];
    const pendingFiles: WireFiles = {};
    for (const el of claims.elements.values()) {
      const stored = replayElements.get(el.id as string);
      if (stored && (storedElementWins(stored, el) ||
          (stored.version === el.version && stored.versionNonce === el.versionNonce))) continue;
      replayElements.set(el.id as string, el);
      this.foldIntoShadow(el);
      pendingElements.push(el);
    }
    for (const [id, file] of Object.entries(claims.files ?? {})) {
      if (id in replayFiles) continue;
      replayFiles[id] = file;
      this.shadowFiles[id] = file;
      pendingFiles[id] = file;
    }
    binding.applySnapshot([...replayElements.values()], appState, replayFiles);
    this.canvasAdopted = this.boardAdopted = true;
    binding.collaboratorsChanged();
    binding.forgetBroadcast(
      pendingElements,
      Object.keys(pendingFiles).length > 0 ? pendingFiles : undefined,
    );
    if (pendingElements.length === 0 && Object.keys(pendingFiles).length === 0) {
      this.dropUnboundClaims();
      this.pushOutcomeUnresolved = false;
      this.tab.unresolvedLivePush = false;
    }
  }

  private finishDeferredReplay(): void {
    if (this.unboundClaims !== null && this.pushInFlight) this.dropUnboundClaims();
  }

  /// The elements and files handed back with no board bound stop being
  /// claims: a board took them, or the person gave them up. Their revisions
  /// on the record go with them.
  private dropUnboundClaims(): void {
    const claims = this.unboundClaims;
    if (claims === null) return;
    this.unboundClaims = null;
    dropClaimRevs(this.record, "elements", claims.elements.keys());
    dropClaimRevs(this.record, "files", Object.keys(claims.files ?? {}));
  }

  /// Make `next` this window's appState claim where it holds fewer keys or
  /// none: each key it leaves out ends, and its revision on the record with
  /// it.
  private narrowAppStateClaim(next: WireAppState | null): void {
    const was = this.appStateClaim;
    this.appStateClaim = next;
    if (was !== null) dropClaimRevs(this.record, "appState", Object.keys(was).filter((key) => next === null || !(key in next)));
  }

  /// This window's appState claim when no push on the wire or queued carries
  /// it, and null otherwise.
  private uncarriedAppStateClaim(): WireAppState | null {
    const carried = this.queued?.claim ?? this.unacked?.claim ?? null;
    return this.appStateClaim === carried ? null : this.appStateClaim;
  }

  /// The appState of this window's push on the wire, which the authority
  /// holds once it has applied that push, and null with none. A queued push
  /// is not on the wire: what the authority holds until it goes out is what
  /// that push's appState is laid over.
  private wireAppState(): WireAppState | null {
    return this.unacked?.appState ?? null;
  }

  /// The scene's appState: the authority's, or the one it will hold for a
  /// push of this window's on the wire, with the keys of the claim a queued
  /// push carries and of this window's claim laid over it.
  private sceneAppState(): WireAppState {
    const held = this.wireAppState() ?? this.shadowAppState;
    return { ...held, ...this.queued?.claim, ...this.appStateClaim };
  }

  /// The board was just handed the scene's appState over the authority's
  /// own: each key of this window's claim or the queued push's shows there
  /// at this window's value, which the authority holds only once a push of
  /// it is acked.
  private maskOverlay(): void {
    for (const key of Object.keys({ ...this.queued?.claim, ...this.appStateClaim })) this.maskedAppStateKeys.add(key);
  }

  /// Push this window's appState claim when no push carries it. Called once a
  /// snapshot has been applied and the canvas has pushed what it holds, at a
  /// bind's replay, and while a save waits. Elements and files that wait for
  /// a canvas go out in that canvas's push, which carries the claim with
  /// them, so with those waiting this sends nothing.
  private offerAppStateClaim(): void {
    if (this.unboundClaims !== null || this.uncarriedAppStateClaim() === null) return;
    this.pushScene([]);
  }

  /// Whether a key the bound canvas offers now is kept as this window's
  /// claim (see `pushScene`): it is while the session still retries and its
  /// tab is writable, before the canvas's first adopt as after it. A canvas
  /// asks at an adopt: a key its board changed and has not offered yet stays
  /// on the board through the handed appState exactly when its offer, had it
  /// come first, would have been kept.
  keepsAppStateClaim(): boolean {
    return !this.retryStopped && !this.isReadOnlyAttach();
  }

  /// A session that stops retrying has no authority left to confirm a claim,
  /// and its claim ends. The stop is an end of the session, and its first end
  /// settles the tab's unsaved mark. A follow of its board's goes on, on the
  /// record's own socket: the session dials no more, and the follow alone
  /// proves where the file is that the tab's held text is written to. The
  /// claim then stays, as every claim of the board's does while it follows:
  /// it passes to the record at the session's end, and the session the life
  /// takes at the address the follow proves offers it. `refused` says the
  /// stop is the follow's phase refusing the attach, which the record reads
  /// first (`followOnRecord`).
  private stopRetrying(refused = false): void {
    this.settleMarkAtEnd();
    this.retryStopped = true;
    if (this.record.follow === null) this.narrowAppStateClaim(null);
    followOnRecord(this.record, refused);
  }

  /// Stop retrying with the board's follow still on, which the record takes
  /// on a socket of its own dialing this one's client id (`followOnRecord`).
  /// The server closes a socket after the refusal it ends, and a close that
  /// reaches it later than the record's dial would have it refuse that dial
  /// as `client-id-in-use`, which stops the board. So the page lets this
  /// socket go first, and what its close would run, runs now.
  private handFollowToRecord(refused: boolean): void {
    this.closeSocket();
    this.stopRetrying(refused);
    this.degrade();
    this.onSocketClosed();
  }

  /// The unsaved mark where this session ends: a stop for good or a release.
  /// The tab of a live board reads saved at each ack, before the authority
  /// has written the file. An end leaves that write to the server, and the
  /// tab unmarked, wherever a session of the server's is left to make it into
  /// the file the tab is on. Three ends leave none. An attach the server
  /// refuses for good attached the page to no session. The server's `closed`
  /// says it has let its session go. And a rename takes the tab to a file the
  /// session at the path it left does not write. Where such an end finds
  /// changes the authority took and has not said it wrote, the tab is marked
  /// unsaved: it reads unsaved, keeps its recovery record,
  /// and its close saves or asks, until a session's flush or snapshot says
  /// the scene is written or the files route takes a save. A line the tab
  /// already has (a write error) stands, and otherwise the line says what the
  /// server did not confirm: writing a scene the tab shows as saved, or the
  /// tab's last edits. What the board holds that no authority took is unsaved
  /// by the tab's own text, and a push in doubt has the mark its lost socket
  /// set.
  ///
  /// Only where a board has adopted this session's scene: the buffer of a
  /// tab no board mirrored holds nothing the session took, and marked unsaved
  /// it would be a classic write's to put over what the authority holds. A
  /// first dial refused for good has heard no server either.
  ///
  /// At the first end only. A later one (a release after a stop) has heard
  /// nothing since, while the classic path that owns the saves from the first
  /// end may have written the scene.
  private settleMarkAtEnd(): void {
    if (this.ended) return;
    this.ended = true;
    if (!this.attachRefused && !this.leavingPath && !this.closedByServer) return;
    if (!this.boardAdopted || !this.serverDirty) return;
    const unconfirmed = this.tab.content === this.tab.saved
      ? DOC_SAVE_SENTENCES.stoppedUnwritten
      : DOC_SAVE_SENTENCES.stoppedUnpushed;
    withholdLiveSave(this.tab, this.tab.saveError ?? unconfirmed);
  }

  private foldIntoShadow(el: WireElement): void {
    const id = el.id;
    if (typeof id === "string") this.shadowElements.set(id, el);
  }

  /// Record what the shadow holds of the parts a push queued as `q` is about
  /// to fold in, the first time it folds each (`QueuedPush.shadowed`).
  private noteShadowed(q: QueuedPush, elements: WireElement[], files: WireFiles | undefined): void {
    const shadowed = (q.shadowed ??= { elements: new Map(), files: new Set() });
    for (const el of elements) {
      const id = el.id;
      if (typeof id === "string" && !shadowed.elements.has(id)) shadowed.elements.set(id, this.shadowElements.get(id));
    }
    for (const id of Object.keys(files ?? {})) {
      if (!(id in this.shadowFiles)) shadowed.files.add(id);
    }
  }

  /// Take the queued push's parts back out of the shadow wherever no frame
  /// has put another copy there since: the authority never had them.
  private unshadowQueued(): void {
    const q = this.queued;
    if (q?.shadowed === undefined) return;
    for (const [id, before] of q.shadowed.elements) {
      if (this.shadowElements.get(id) !== q.elements.get(id)) continue;
      if (before === undefined) this.shadowElements.delete(id);
      else this.shadowElements.set(id, before);
    }
    const files = q.shadowed.files;
    this.shadowFiles = Object.fromEntries(
      Object.entries(this.shadowFiles).filter(([id, file]) => !(files.has(id) && file === q.files?.[id])),
    );
  }

  /// Send the queued push in its turn, with nothing of this window's on the
  /// wire. While a resolution's request for this path is out it stays
  /// queued: its elements were taken from the canvas before the request went
  /// out, and it goes when the answer is dealt with, or not at all where the
  /// tab takes the disk's scene (`tookDisk`).
  private drainQueued(): void {
    const q = this.queued;
    if (!q) return;
    if (resolutionsOut.has(this.path)) {
      this.heldForResolution = true;
      return;
    }
    this.queued = null;
    if (q.elements.size === 0 && q.appState === null && q.files === null) return;
    // The authority replaces its appState with this push's, and a peer's
    // change to another key may have reached it while the push waited. So
    // the appState is built here, over the authority's as it is at this ack,
    // with the claim the push carries laid over it.
    if (q.appState !== null) q.appState = { ...this.shadowAppState, ...q.claim };
    this.sendPush(q, [...q.elements.values()]);
  }

  private sendPush(q: QueuedPush, elements: WireElement[]): void {
    this.pushInFlight = true;
    this.pushOutcomeUnresolved = true;
    this.unacked = q;
    // A key the claim holds at the value the push carries, with a revision
    // on the record, goes at that revision. Every other key goes at the
    // revision it joined the push at, when it has one: one picked again at
    // another value after it joined a push still queued, whose revision on
    // the record is that later pick's, and one the claim lost meanwhile (its
    // tab turned read only and back), which has none there. A write of the
    // tab's text sent after the key joined still covers the value the push
    // carries: the write's answer drops it from the push. A release before
    // that answer hands it back at that revision where the session's claim
    // has lost the key, and the answer still retires it; a claim that still
    // holds the key keeps its newer value.
    const carried = new Map<string, number>();
    for (const [key, value] of Object.entries(q.claim ?? {})) {
      const rev = this.record.claimRevs.appState.get(key);
      if (rev !== undefined && this.appStateClaim?.[key] === value) carried.set(key, rev);
      else {
        const joined = q.claimRevs?.get(key);
        if (joined !== undefined) carried.set(key, joined);
      }
    }
    q.claimRevs = carried;
    q.wire = this.send({
      type: "push",
      elements,
      ...(q.appState !== null ? { appState: q.appState } : {}),
      ...(q.files !== null ? { files: q.files } : {}),
    });
  }

  /// The push on the wire is answered: the queued one takes its turn, and
  /// with none left every push of this window's has a known outcome. A push
  /// the drain puts on the wire, or one it holds queued for a resolution's
  /// request, has none yet, and a fallback save waits for it too.
  private pumpQueue(): void {
    this.drainQueued();
    if (!this.pushInFlight && this.queued === null) this.clearPushInFlight("settled");
  }

  /// No resolution's request is out for this session's path any more
  /// (`resolutionsOut`): what was held goes. The queued push takes the turn
  /// it was held at, on the socket it was queued for, and the canvas offers
  /// again what it kept, with the appState claim after it. A session that
  /// held nothing sends nothing.
  resolutionSettled(): void {
    if (!this.heldForResolution) return;
    this.heldForResolution = false;
    const up = this.ws !== null && this.ws.readyState === WebSocket.OPEN && this.haveSnapshot;
    if (up && !this.pushInFlight && this.queued !== null) this.pumpQueue();
    this.binding?.flushPendingLocal();
    this.finishDeferredReplay();
    this.offerAppStateClaim();
    this.checkFlushWaiters();
  }

  /// Whether the life this session is of holds a classic write of its tab
  /// asked for now, saying why on the save line (`boardRefusesClassicWrite`);
  /// `saveHere` says the write is the person's Save here of the tab.
  refusesClassicWrite(saveHere: boolean): boolean {
    return boardRefusesClassicWrite(this.record, saveHere);
  }

  /// Whether this session carries `record`'s follow: it is of that record's
  /// life and still dials. One released, or one that stopped retrying (the
  /// server closed it, or refused it for good), carries none, and the record
  /// carries the follow on itself (`followOnRecord`).
  carriesFollowOf(record: BoardRecord): boolean {
    return this.record === record && !this.closedByUs && !this.retryStopped;
  }

  /// Whether this session was made for the tab life `record` is of.
  isOfRecord(record: BoardRecord): boolean {
    return this.record === record;
  }

  /// Whether the tab life this session was made for is open (`liveTab`).
  /// One of a life that closed, lingering for its release, answers nothing
  /// for a tab reopened under its id (`liveRegistrySession`).
  isOfLiveTab(): boolean {
    return this.liveTab !== null;
  }

  /// Whether this session was made for the tab life `lifetime`.
  isOfLifetime(lifetime: string): boolean {
    return this.record.lifetime === lifetime;
  }

  /// Whether this session stopped for its life's stop and that stop has
  /// ended since: a chosen Reload installed the file's text, and the life's
  /// next dial mints an id of its own, which this session, halted, never
  /// dials. A session that stopped on its own (`stopRetrying`: the server
  /// closed it or refused it for good) and one whose life's stop still
  /// stands (a pane move, a failed Reload) have not.
  outlivedStop(): boolean {
    return this.halted && !this.record.stopped;
  }

  /// A write of the tab's text landed, or a session took it and could not
  /// write the file, while this session stayed registered for the life (a
  /// degraded one whose classic write it was): the claims it holds that
  /// changed at or before the write went out (`bound`) retire, as the
  /// record's do (`retireClaims`), so the snapshot this session takes next
  /// has none of them laid over it or offered. A claim changed since stays.
  /// A value a push still queued carries from at or before then goes from
  /// that push too, by its own revision (`retireAppStateClaimTo`).
  retireCoveredClaims(bound: number): void {
    const left = claimsLeftPast(this.record, bound, this.appStateClaim, this.unboundClaims);
    this.retireAppStateClaimTo(left.appState, () => bound);
    this.unboundClaims = left.unbound;
  }

  /// A push an earlier session of this life kept on its socket past its
  /// release was acked after this session took the claim the release left
  /// (`retireAckedAppState`): each key it carried that is still at the
  /// revision it had as that push went out (`revs`) is the authority's, and
  /// retires from this session's claim, with its revision. A key picked
  /// again since stays, to be offered. A push still queued goes without each
  /// key it carries at or below the acked revision of that key: the acked
  /// pick, or an older one it replaced. The ack names the version the
  /// authority took that push at (`version`), which judges the appState
  /// the board is handed for what retired (`reconcileRetiredOverlay`).
  retireAckedClaim(revs: ReadonlyMap<string, number>, version: number): void {
    this.retireAppStateClaimTo(appStateLeftPastAck(this.record, this.appStateClaim, revs), (key) => revs.get(key) ?? -Infinity, version);
  }

  /// Make `left`, what a retirement leaves of this window's appState claim,
  /// the claim. A push on the wire or queued that carried the claim it
  /// replaces carries `left` from here: the ack of the one on the wire ends
  /// the claim by identity, as it would have ended the claim it carried,
  /// and the queued one's drain lays only `left` over the authority's
  /// appState, so no key the retirement ended goes out again in it. A push
  /// that carries an older claim, one a pick replaced while the session took
  /// no push (a degraded one, or one whose resolution's request is out),
  /// loses each key the retirement covers by the revision the key had as it
  /// joined that push, at or below `bound` of the key (`claimLeftInPush`),
  /// and keeps the rest as it carried them, so neither its drain nor an
  /// offer that joins it later brings a covered value back. That holds
  /// where the claim is left whole too: a key picked again since keeps its
  /// later pick in the claim, to be offered, while the older value it
  /// replaced still waits in the push. Only a queued push's keys go out
  /// again. Of the one on the wire, its ack reads its identity and its keys,
  /// which then show at the authority's values, and a release before that
  /// ack hands each key it still carries that the claim has lost back to the
  /// claim, unless the tab is read only, the claim ended as the session
  /// stopped retrying with no follow (`stopRetrying`), or a Reload gave that
  /// push up (`releaseUnaccepted`). A queued push left with no key of this
  /// window's sends no appState, as at `endAppStateClaim`: the authority's
  /// own sent back would put it over a peer's change still on its way. The
  /// board is then handed what the retirement left
  /// (`reconcileRetiredOverlay`), judged by `ackVersion` where an ack on a
  /// socket an earlier session kept retired the claim.
  private retireAppStateClaimTo(left: WireAppState | null, bound: (key: string) => number, ackVersion?: number): void {
    const was = this.appStateClaim;
    this.appStateClaim = left;
    const queuedClaim = this.queued?.claim ?? null;
    if (this.unacked !== null && this.unacked.claim === was) this.unacked.claim = left;
    if (this.queued !== null && this.queued.claim === was) this.queued.claim = left;
    if (this.unacked !== null && this.unacked.claim !== left) this.unacked.claim = claimLeftInPush(this.unacked, bound);
    if (this.queued !== null && this.queued.claim !== left) this.queued.claim = claimLeftInPush(this.queued, bound);
    if (this.queued !== null && queuedClaim !== null && this.queued.claim === null) this.queued.appState = null;
    this.reconcileRetiredOverlay({ ...queuedClaim, ...was }, ackVersion);
  }

  /// A retirement left `before`, the keys the claim and the queued push laid
  /// over the authority's appState, with some ended or at another value. A
  /// key the board was handed at this window's value (`maskOverlay`) still
  /// shows a value no push will send, and the tab's buffer would serialize
  /// it and be confirmed saved with it: the board is handed the scene's
  /// appState again, what is left of the overlay laid over the authority's.
  /// That is the authority's only when the frame that set it is at or past
  /// the version the write's answer named; otherwise the frame of that
  /// version is still on its way, and handing the older one now would show
  /// a value the authority has left. The hand is then owed to that frame
  /// (`owedAppStateVersion`), which makes it whether or not it names an
  /// appState: the server names none where the write named the appState it
  /// already held, and the key the board shows at this window's value would
  /// stay there. A hand made at once pays one owed to a frame at or before
  /// the version of the appState held.
  ///
  /// A retirement at the ack of a push an earlier session of the life kept
  /// on its socket is judged by the version that ack names (`ackVersion`)
  /// instead: while this session holds the tab, the tab's version is the
  /// one this session's own frames left, which that ack does not move. A
  /// frame older than the ack predates the acked push, and handing its
  /// appState would show a value that push replaced until this session's
  /// socket brings the update for it, to which the hand is owed in the same
  /// way.
  private reconcileRetiredOverlay(before: WireAppState, ackVersion: number | undefined): void {
    const after: WireAppState = { ...this.queued?.claim, ...this.appStateClaim };
    let masked = false;
    for (const [key, value] of Object.entries(before)) {
      if (key in after && JSON.stringify(after[key]) === JSON.stringify(value)) continue;
      if (this.maskedAppStateKeys.delete(key)) masked = true;
    }
    if (!masked || !this.canvasAdopted || !this.haveSnapshot) return;
    const current = this.tab.authorityVersion == null || this.shadowAppStateVersion == null || this.shadowAppStateVersion >= this.tab.authorityVersion;
    const currentAtAck = ackVersion !== undefined && this.shadowAppStateVersion !== null && this.shadowAppStateVersion >= ackVersion;
    if (ackVersion === undefined ? !current : !currentAtAck) {
      const target = ackVersion ?? this.tab.authorityVersion!;
      this.owedAppStateVersion = Math.max(this.owedAppStateVersion ?? target, target);
      return;
    }
    if (this.owedAppStateVersion !== null && this.shadowAppStateVersion !== null && this.owedAppStateVersion <= this.shadowAppStateVersion) {
      this.owedAppStateVersion = null;
    }
    // The board takes it in place of its own (`noteOffer`).
    this.offeredAppState = null;
    this.binding?.applyUpdate({ elements: [], appState: this.sceneAppState() });
  }

  /// Whether the session sends no push for now and its board keeps what it
  /// offers: a resolution's request for its path is out, it holds the
  /// server's word that its file went while the page's own move was taking
  /// the path away, or its board follows a move of its file, whose sockets
  /// take nothing until a snapshot proves where the file is. A save asked for
  /// meanwhile falls back to no classic write.
  holdsPushes(): boolean {
    return resolutionsOut.has(this.path) || this.removedHeld || this.record.follow !== null;
  }

  /// The person's edits of the board, as its offers bring them: an element
  /// at a version the board has not offered before, an appState other than
  /// the one it offered last since it took the authority's, or a file it has
  /// not offered. A board offers again what stayed local after a remote
  /// change, and what a drop or a snapshot handed back to it, which is no new
  /// edit (`noteLocalEdit`).
  ///
  /// Only a seed from a buffer puts an element on the board at a lower
  /// version than it held. A resolution's answer that takes the disk seeds
  /// the board under its live session, so `tookDisk` forgets the versions
  /// offered: the board's next change of such an element is an edit, at
  /// whatever version. A snapshot never lowers a version on the board, which
  /// keeps its own newer copy, and the copies it offers again after one are
  /// no edit. An appState the authority hands the board replaces the board's
  /// own, so the offer remembered from before it is forgotten there: picking
  /// that value again is an edit.
  private noteOffer(elements: WireElement[], appState: WireAppState | undefined, files: WireFiles | undefined): void {
    let edited = false;
    for (const el of elements) {
      const id = el.id as string;
      const version = typeof el.version === "number" ? el.version : 0;
      if ((this.offeredVersions.get(id) ?? -1) < version) {
        this.offeredVersions.set(id, version);
        edited = true;
      }
    }
    if (appState !== undefined) {
      const key = JSON.stringify(appState);
      if (key !== this.offeredAppState) {
        this.offeredAppState = key;
        edited = true;
      }
    }
    for (const id of Object.keys(files ?? {})) {
      if (this.offeredFiles.has(id)) continue;
      this.offeredFiles.add(id);
      edited = true;
    }
    if (edited) noteLocalEdit(this.tabId);
  }

  /// The tab takes the disk's scene through a conflict's resolution, which
  /// runs no load. What this session held of the scene that goes is void with
  /// it. The appState claim ends (`endAppStateClaim`). The queued push is
  /// dropped: its elements are of the scene the person gave up, and sent
  /// after the Reload they would come back on the server alone, on no board.
  /// Its parts come back out of the session's own copy of the authority's
  /// scene, which the authority never had: a board bound later in this
  /// session is replayed that copy, and would get them back. Nothing held for
  /// the resolution's request is offered again when it settles. The versions
  /// and the appState the board offered are forgotten (`noteOffer`), and so
  /// is the conflict this session heard, which the Reload ended. A push on
  /// the wire is the authority's to answer.
  ///
  /// Mostly the tab's buffer is the answer's and its board is seeded again
  /// from it, which drops what the board held, and the server holds nothing
  /// unwritten of the disk's scene, whatever an update of the Reload said
  /// before its answer. With `keepsScene` the session has heard another
  /// writer's change past the answer, and the tab keeps the scene the session
  /// heard instead of the answer's older one: a bound board takes that scene
  /// in place of its own, and the server's dirty state stays as the frames
  /// said it, the later change unwritten until its flush.
  tookDisk(keepsScene = false): void {
    if (this.unacked !== null) this.unacked.tookDisk = true;
    this.endAppStateClaim();
    this.heldForResolution = false;
    this.offeredVersions.clear();
    this.offeredAppState = null;
    this.shadowConflicted = false;
    this.conflictDisk = undefined;
    this.unshadowQueued();
    if (!keepsScene) {
      this.serverDirty = this.handedUnwritten = false;
      this.endOwnPushUnflushed();
    }
    if (this.queued !== null) {
      this.queued = null;
      if (!this.pushInFlight) this.clearPushInFlight("settled");
    }
    // Elements and files handed back with no board are of that scene too,
    // the pushes they came from among what the person gave up. A load or a
    // release that follows would otherwise hand them to the record. With
    // nothing left on the wire or queued the session's push has a known
    // outcome, but only once its socket's snapshot is in: before it, a push
    // an earlier socket or session left in doubt may sit unwritten in the
    // authority, and that first snapshot judges it.
    if (this.unboundClaims !== null) {
      this.dropUnboundClaims();
      if (this.haveSnapshot && !this.pushInFlight && this.queued === null) this.clearPushInFlight("settled");
    }
    if (keepsScene && this.binding !== null && this.haveSnapshot) {
      this.binding.replaceScene([...this.shadowElements.values()], this.sceneAppState(), this.shadowFiles);
    }
  }

  /// A Reload this tab asked for was answered with a scene older than a
  /// later writer's change this session heard, and the person made no edit
  /// since the choice (`keptPastReload`). Where this session holds this
  /// socket's snapshot and a bound board has adopted its scene, the tab
  /// keeps the scene the session heard and its version: what the person
  /// gave up goes as at any Reload (`tookDisk`), and the board takes that
  /// scene in place of its own, which the tab mirrors.
  ///
  /// With no board bound the session keeps nothing and answers false: the
  /// tab takes the answer whole, its version included, as at any Reload. Its
  /// buffer is what a save writes until a board mirrors another, and a save
  /// names the tab's version: the session's later one over the answer's
  /// older scene would have the server's replace take out the later change.
  /// The next board's bind replays the session's scene over that buffer, an
  /// older copy losing to the session's. A session that is not attached, or
  /// has no snapshot on its socket yet, answers false too: the snapshot
  /// still to come brings the later change.
  keepsHeardScene(): boolean {
    if (this.status !== "attached" || !this.haveSnapshot) return false;
    if (this.binding === null || !this.canvasAdopted) return false;
    this.tookDisk(true);
    return true;
  }

  /// The backing file vanished on disk. Route into the missing-file
  /// machinery; the acquire/release effect releases this session on the
  /// fileMissing flip and the classic recovery UX takes over.
  ///
  /// A push in flight on this socket is answered by that word. The authority
  /// answers frames in order, so the push reached it after it let its file
  /// go, and chan-server takes no push into such a session: it refuses it by
  /// the name `removed`. Elements merge by version, so a push that a server
  /// of the previous release takes all the same lands once. The push is not
  /// left in doubt, which would hold Save here for a file that is not coming
  /// back: the board's changes are the tab's unsaved scene, and Save here is
  /// the person's way to write it again. A push whose socket was lost before
  /// this one is answered by nothing heard here, and stays in doubt.
  ///
  /// While a move this page asked for, which captured the tab with this
  /// session holding its board, is taking the path away
  /// (`heldByOwnMoveWith`), that word is the move's own: chan-server says it
  /// on the path the file left once the rename is done, before it answers the
  /// move, and refuses as `removed` a push it reads after the move's write.
  /// The file is where the move put it and the answer takes the tab there, so
  /// the tab is not marked missing and keeps the file time and version it
  /// names. The word is held instead (`removedHeld`): the session sends
  /// nothing more, and what it had on the wire or queued goes back to the
  /// board, which offers it to the session at the tab's next path, or to this
  /// one where the move's entry is released with the tab still here
  /// (`ownMoveEnded`). Until then that stroke is the tab's unsaved scene by
  /// the tab's own text. Any other session at a path such a move takes away,
  /// one taken after the send or whose tab no entry holds included, reads the
  /// word as any session does: no entry ends a hold of it.
  private fileWent(): void {
    this.takeHeldFramesWord();
    this.endNoFileWait();
    if (this.pushInFlight) this.clearPushInFlight("settled");
    if (heldByOwnMoveWith(this.tabId, this.holder())) {
      this.removedHeld = true;
      this.releaseUnaccepted();
      this.queued = null;
      return;
    }
    this.tab.savedMtimeNs = null;
    this.tab.savedMtime = null;
    this.tab.authorityVersion = null;
    // The word is of this session's life. A tab reopened under its id while
    // this session lingers is another life, which hears of its file itself.
    if (this.liveTab !== null) markTabFileMissing(this.tabId);
  }

  /// The board as a word that its file went names it: this session, with the
  /// life's client id (`heldByOwnMoveWith`, `checkFileAfterRefusedAttach`).
  private holder(): BoardHolder {
    return { session: this, client: this.record.client };
  }

  /// The entry of a move of this page's that captured the tab with this
  /// session holding its board was released with the tab here: the move was
  /// refused, failed, or answered where the page could not hear it. A word
  /// that the file went, held meanwhile (`removedHeld`), was of a moment that
  /// has passed, so the session asks again, by a dial, which every scene
  /// socket answers with a snapshot: a session whose file did go says so once
  /// more, and the tab is then missing its file with its scene; one a failed
  /// rename left as it was answers as before the move, and the board offers
  /// it the strokes it refused. A session that has stopped for good dials
  /// nothing, and the files route is asked about its tab. True where the
  /// session dialed.
  ownMoveEnded(): boolean {
    if (!this.removedHeld) return false;
    this.removedHeld = false;
    if (this.closedByUs || this.retryStopped) return false;
    if (this.status === "attached") this.setStatus("reconnecting");
    this.dial();
    return true;
  }

  private send(frame: unknown): string | undefined {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN || this.echoPending()) return;
    try {
      const wire = JSON.stringify(frame);
      this.ws.send(wire);
      return wire;
    } catch {
      // The close handler owns recovery.
      return undefined;
    }
  }

  /// A replace refused this push before applying any part of it. Only the
  /// live board may offer it again. Keep the same slot and claims through
  /// every challenge, so the queued successor waits for a real ack.
  private retryPush(replace: string): void {
    if (!this.pushInFlight || this.echoPending()) return;
    const ws = this.ws;
    const push = this.unacked;
    if (!ws || ws.readyState !== WebSocket.OPEN || !push?.wire || this.holdsPushes() || push.tookDisk) {
      // A Reload already discarded this push. Handing it back to a board
      // that binds later would bring back the strokes it gave up.
      if (push?.tookDisk) this.unacked = null;
      this.refusePush();
      this.onSocketClosed();
      return;
    }
    try {
      ws.send(JSON.stringify({ type: "replace-seen", replace }));
      if (ws.readyState === WebSocket.OPEN) ws.send(push.wire);
      if (ws.readyState === WebSocket.OPEN) return;
    } catch {
      // A failed send leaves the outcome in doubt until a fresh snapshot.
    }
    this.closeSocket();
    this.onSocketClosed();
  }

  private refusePush(): void {
    this.closeSocket();
    this.releaseUnaccepted();
    this.queued = null;
    this.clearPushInFlight("settled");
  }

  // ---- board opt-in ------------------------------------------------------

  /// What a dial opts in with: nothing for a life that runs as a legacy
  /// board, else the life's client id. The id is minted fresh while the
  /// board holds no work and no server has echoed its id, at the life's
  /// first dial and at one after a dial whose answer was lost, where the
  /// server may hold the earlier id bound to a socket that is gone. From the
  /// first echo, once a move's answer from a server that may bind ids has
  /// the board look its file up by its id or rekeys its tab keeping it
  /// (`moveHinted`, `boardRekeyed`), or once the board holds work, every dial
  /// of the life, of every session the life takes, carries that id with
  /// `resume=1`.
  private boardDial(): BoardOptIn | undefined {
    const record = this.record;
    if (record.legacy) return undefined;
    if (record.client !== null && (record.admitted || this.holdsWork())) {
      return { client: record.client, resume: true };
    }
    record.client = newUuid();
    return { client: record.client, resume: false };
  }

  /// Whether the board holds work of this window's: a claim (queued, handed
  /// back with no board, or an appState key), a push on the wire or in
  /// doubt, or text that differs from the tab's saved text, which is where a
  /// change the board made reaches. The board's own pending term is not
  /// asked: a board seeded from the buffer reads its whole scene as pending
  /// until a snapshot marks it. The life's record asks it too, of a session
  /// still registered for the tab (`recordHoldsWork`).
  holdsWork(): boolean {
    if (!this.nothingClaimed() || this.pushInFlight || this.pushOutcomeUnresolved) return true;
    return this.tab.unresolvedLivePush === true || this.tab.content !== this.tab.saved;
  }

  /// Whether the current socket opted in and its first snapshot has not yet
  /// echoed the client id and named the path it dialed. Nothing goes out on
  /// such a socket.
  private echoPending(): boolean {
    return this.optIn !== null && this.snapshotSocket !== this.ws;
  }

  /// The first snapshot on a socket that opted in. A server that takes the
  /// opt-in echoes the client id the socket dialed and names the path it
  /// dialed, and only then is the snapshot taken: the life counts as
  /// admitted. One that echoes nothing and names the path dialed is an older
  /// server's, which the board runs under only at a work-free open of a life
  /// no server admitted: the life runs as a legacy board from here on. Any
  /// other snapshot stops the board (`stopOnRecord`). Answers whether the
  /// snapshot may be taken.
  ///
  /// A first snapshot held for the no-file rule's wait leaves the socket with
  /// none taken, so the next one on it is judged here too. Once the socket
  /// echoed the id, one that names no id at the path dialed is the snapshot
  /// a resolution in any window fans to every socket of the file, and it is
  /// taken; another id or another path is judged as a first.
  private takesBoardEcho(f: Extract<ServerFrame, { type: "snapshot" }>): boolean {
    const optIn = this.optIn!;
    if (this.echoedOnSocket && f.client === undefined && f.path === optIn.path) return true;
    if (f.client === optIn.client && f.path === optIn.path) {
      this.record.admitted = true;
      this.echoedOnSocket = true;
      return true;
    }
    if (f.client === undefined && f.path === optIn.path && !this.record.admitted && !this.holdsWork()) {
      this.record.legacy = true;
      this.optIn = null;
      return true;
    }
    this.stopOnRecord();
    return false;
  }

  /// The server could not bind the board's client id to the scene it
  /// dialed: a first snapshot that echoes another id, echoes none on a life
  /// a server admitted or on a board that holds work, or names another
  /// path, a refusal of the id (`BOARD_STOP_REASONS`), or a word of a move
  /// that proves nothing (`judgeBoardAnswer`). The board stops for its tab's life, a session
  /// the life takes later included, until the person reopens the tab, whose
  /// new life dials with an id of its own, or a load or a Reload's answer
  /// installs the file's text in it (`bufferEnded`), after which the life
  /// mints a new id.
  private stopOnRecord(): void {
    this.record.stopped = true;
    // The stop is terminal: no later answer moves the board.
    this.record.follow = null;
    this.haltStopped();
  }

  /// Stop a session of a stopped life. Nothing the socket said is taken and
  /// nothing more is dialed or sent. What the session claims stays, unlike
  /// at `stopRetrying`, and passes to the record at its end: the board keeps
  /// what it shows, a push on the wire or queued goes back to it, and the
  /// tab reads unsaved with its line, its text there to download.
  private haltStopped(): void {
    this.retryStopped = true;
    this.halted = true;
    this.clearReconnectTimer();
    this.clearAttachTimer();
    this.releaseUnaccepted();
    this.queued = null;
    this.clearPushInFlight("unresolved");
    this.closeSocket();
    this.degrade();
    withholdLiveSave(this.tab, BOARD_STOPPED_REASON);
  }

  // ---- a board's follow of a move ----------------------------------------

  /// The current socket as its answers are read (`judgeBoardAnswer`). A
  /// first snapshot held for the no-file rule's wait (`onSnapshot`) passed
  /// its echo on this socket, so the socket counts as answered: a move on
  /// its way heard during that wait is followed, the held snapshot let go
  /// with the socket.
  private attempt(): BoardAttempt {
    return { path: this.dialedPath, client: this.record.client, firstAnswer: this.answersOnSocket === 1, answered: this.haveSnapshot || this.noFileSnapshot !== null };
  }

  /// A `moved` on the current socket. A board that opted in to nothing never
  /// follows one: a conforming server sends it none, so one that comes is no
  /// word of a move.
  private onMoved(f: Extract<ServerFrame, { type: "moved" }>): void {
    if (this.optIn === null) return;
    this.takeFollowVerdict(judgeBoardAnswer(this.record.follow, this.attempt(), f)!);
  }

  /// Act on a verdict read off the current socket other than a snapshot's.
  /// The answer ends the socket's attempt: whatever comes after it on that
  /// socket is not read, and the next dial is the follow's current phase.
  private takeFollowVerdict(verdict: BoardFollowVerdict): void {
    const record = this.record;
    switch (verdict.kind) {
      case "hop": {
        if (!hopBoardFollow(record, record.follow ?? this.startFollow("none"), verdict)) {
          this.stopOnRecord();
          return;
        }
        this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
        this.endAttempt();
        return;
      }
      case "redial":
        if (verdict.hint) {
          if (record.follow === null) this.startFollow("provisional");
          else if (record.follow.evidence === "none") record.follow.evidence = "provisional";
        }
        this.endAttempt();
        return;
      case "stop":
        this.stopOnRecord();
        return;
      case "abort":
      case "commit":
      case "absent":
        return;
    }
  }

  /// The answer of a move this page asked for, which captured this session's
  /// board, says its file may have moved (`moveHinted`), with `evidence` its
  /// word of the move: the board looks its file up at the path it holds with
  /// its id, as at a `moved` still on its way, ending the current socket's
  /// attempt. A word that the file went, held for that move (`removedHeld`),
  /// is of the moment the lookup now asks about, and ends with it. A follow
  /// already running keeps its phase, its evidence only ever made stronger.
  followOwnMove(evidence: MoveEvidence): void {
    const follow = this.record.follow;
    if (follow !== null) {
      if (evidence === "provisional" && follow.evidence === "none") follow.evidence = evidence;
      return;
    }
    this.removedHeld = false;
    this.startFollow(evidence);
    this.endAttempt();
  }

  /// Start the record's follow at the path the session holds.
  private startFollow(evidence: MoveEvidence): BoardFollow {
    const follow: BoardFollow = { from: this.path, renames: renamesFollowed(this.tabId), phase: "old-path", target: this.path, hops: [], evidence };
    this.record.follow = follow;
    return follow;
  }

  /// End the current socket's attempt and dial the follow's phase in backoff.
  private endAttempt(): void {
    this.closeSocket();
    this.onSocketClosed(true);
  }

  /// A follow's first snapshot on a socket, its echo and the no-file rule
  /// passed. One at the path the session holds ends the follow with nothing
  /// moved, and is taken as any socket's first. One at a destination moves
  /// the board in one turn: the tab follows the file there (its path, its
  /// rename count, its caret and its missing mark), the session takes the
  /// destination as its path, and the appState keys this window picked that
  /// the snapshot already holds at the same values stop being claims, so
  /// only what the authority lacks is offered once the snapshot is applied.
  /// A tab no longer where the follow started takes nothing, and the session
  /// dials again where it is. Answers whether the snapshot is taken.
  private settleFollow(f: Extract<ServerFrame, { type: "snapshot" }>): boolean {
    const follow = this.record.follow!;
    const verdict = judgeBoardAnswer(follow, this.attempt(), f);
    if (verdict?.kind === "stop") {
      this.stopOnRecord();
      return false;
    }
    this.record.follow = null;
    endFollowLine(this.tab);
    if (verdict?.kind !== "commit") return true;
    if (renamesFollowed(this.tabId) !== follow.renames ||
        !followTabToPath(this.tabId, this.record.lifetime, this.path, follow.target)) {
      this.endAttempt();
      return false;
    }
    this.path = follow.target;
    this.dropHeldAppStateClaim(f.appState);
    return true;
  }

  /// Drop each key of this window's appState claim that `held` holds at the
  /// same value: the authority has it, and nothing is left to offer of it.
  private dropHeldAppStateClaim(held: WireAppState): void {
    const claim = this.appStateClaim;
    if (claim === null) return;
    const left = Object.entries(claim).filter(([key, value]) => JSON.stringify(held[key]) !== JSON.stringify(value));
    if (left.length < Object.keys(claim).length) this.narrowAppStateClaim(left.length > 0 ? Object.fromEntries(left) : null);
  }

  // ---- socket lifecycle ------------------------------------------------

  private dial(): void {
    if (clientDetached()) return;
    this.clearReconnectTimer();
    this.clearAttachTimer();
    if (this.pushInFlight) this.clearPushInFlight("unresolved");
    this.closeSocket();
    this.sawFrameOnSocket = false;
    this.answersOnSocket = 0;
    this.echoedOnSocket = false;
    this.shadowAppStateVersion = null;
    this.maskedAppStateKeys.clear();
    this.owedAppStateVersion = null;
    const optIn = this.boardDial();
    // A board that follows a move dials its current phase.
    const path = this.record.follow?.target ?? this.path;
    let ws: WebSocket;
    try {
      ws = createSocket(sceneWsUrl(path, optIn));
    } catch {
      this.onSocketClosed();
      return;
    }
    this.ws = ws;
    this.dialedPath = path;
    this.optIn = optIn === undefined ? null : { client: optIn.client, path };
    this.attachTimer = setTimeout(() => {
      // No frame within the window: count the dial as failed.
      if (!this.sawFrameOnSocket) this.closeSocket(), this.onSocketClosed();
    }, SCENE_ATTACH_TIMEOUT_MS);
    // Every dial answers with a full snapshot (no incremental catch-up in the scene contract), so `attached` always waits for it; an open socket alone promotes nothing.
    ws.onopen = () => {};
    ws.onmessage = (m) => {
      if (ws !== this.ws) return;
      let frame: ServerFrame;
      try {
        frame = JSON.parse(m.data as string) as ServerFrame;
      } catch {
        return;
      }
      if (!this.sawFrameOnSocket) {
        this.sawFrameOnSocket = true;
        serverSupportsSceneSync = true;
        this.clearAttachTimer();
        this.onChannelUp();
        // A socket a release kept for its push's answer arms no bound on its
        // snapshot: the session is gone, and a degrade at that bound would
        // give its tab a session's state again.
        if (frame.type === "hello" && !this.closedByUs) {
          this.attachTimer = setTimeout(() => {
            console.warn("[chan] scene session: no snapshot after the hello, degrading", this.path);
            this.degrade();
          }, SCENE_SNAPSHOT_TIMEOUT_MS);
        }
      } else {
        this.clearAttachTimer();
      }
      if (frame.type !== "hello") this.answersOnSocket += 1;
      this.settleCheckDepth += 1;
      try {
        this.onFrame(frame);
      } finally {
        this.settleCheckDepth -= 1;
      }
      this.checkSettleWaiters();
    };
    ws.onclose = () => this.onSocketClosed();
    ws.onerror = () => {
      // onclose follows; nothing to do here.
    };
  }

  private onChannelUp(): void {
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    this.reconnectAttempts = 0;
    this.droppedAt = 0;
  }

  /// The current socket closed, or was let go. `local` says the session let
  /// it go itself to dial again (`endAttempt`), which says nothing of
  /// whether the server speaks scene sync.
  private onSocketClosed(local = false): void {
    if (this.answerWait !== null) {
      this.ws = null;
      this.endAnswerWait();
      return;
    }
    // The frames held on the socket that closed are never taken over its
    // snapshot (`takeHeldFramesWord`).
    this.takeHeldFramesWord();
    this.clearAttachTimer();
    this.shadowAppStateVersion = null;
    this.maskedAppStateKeys.clear();
    this.owedAppStateVersion = null;
    this.ws = null;
    this.releaseUnaccepted();
    this.clearPushInFlight("unresolved");
    this.queued = null;
    this.checkSettleWaiters();
    if (this.closedByUs || this.retryStopped) return;
    // Capability probe: the first scene-ws connect that closes before
    // any frame means an old server; latch module-wide and go quiet.
    if (!local && serverSupportsSceneSync === null && !this.sawFrameOnSocket) {
      serverSupportsSceneSync = false;
    }
    if (serverSupportsSceneSync === false) {
      this.setStatus("off");
      this.stopRetrying();
      return;
    }
    if (this.droppedAt === 0) this.droppedAt = Date.now();
    this.reconnectAttempts += 1;
    const inGrace =
      this.reconnectAttempts <= SCENE_RECONNECT_GRACE_ATTEMPTS &&
      Date.now() - this.droppedAt < SCENE_RECONNECT_GRACE_MS;
    if (this.status === "attached" || this.status === "reconnecting") {
      this.setStatus(inGrace ? "reconnecting" : "degraded");
    } else if (this.status === "connecting" && !inGrace) {
      this.setStatus("degraded");
    }
    this.checkFlushWaiters();
    const delay = this.backoffMs;
    this.backoffMs = Math.min(this.backoffMs * 2, WS_RECONNECT_BACKOFF_MAX_MS);
    this.reconnectTimer = setTimeout(() => this.dial(), delay);
  }

  /// End the wait for the `removed` of an authority whose snapshot names no
  /// file time, with the snapshot kept for it and the frames held behind it.
  private endNoFileWait(): void {
    if (this.noFileTimer !== null) clearTimeout(this.noFileTimer);
    this.noFileTimer = null;
    this.noFileSnapshot = null;
    this.noFileDeferred = [];
  }

  /// Read what the frames held behind a first snapshot kept for its file
  /// say, where that snapshot will never be taken over them: the socket they
  /// came on goes, the session ends or stops, the file went, or a later
  /// snapshot on the socket takes its place. They are read in their order,
  /// as frames read at once are, but for what the board was never handed. A
  /// flush: the file's time a save names, its error, and whether the
  /// authority holds anything unwritten. An update: the version a save
  /// names, and that what the authority has not written holds another
  /// writer's change the buffer lacks (`handedUnwritten`): the board was
  /// never handed it, and is handed nothing here, so the tab is never left
  /// naming both that authority's file time and the version of a change the
  /// buffer lacks (below). Conflict and cursor frames are dropped. The list
  /// is emptied.
  ///
  /// `leavesSave`: a later snapshot on the socket follows the read in the
  /// same task. A bound board is handed that snapshot where it is laid
  /// (`onSnapshot`), if the session takes it, and a flush error among the
  /// frames fails no Save waiting on the board's flush (`onFlush`).
  private takeHeldFramesWord(leavesSave = false): void {
    const held = this.noFileDeferred;
    this.noFileDeferred = [];
    // A save names the tab's file time and version, and the authority takes
    // one that names both of its own whatever the buffer lacks. An update
    // here was never handed to the board, so the buffer lacks its change:
    // once one is read, a flush after it names no file time, and once a
    // flush has named one, an update after it names no version. A save is
    // then met as a conflict, and the person is asked.
    let unhanded = false;
    let timed = false;
    for (const f of held) {
      if (f.type === "flush") {
        this.onFlush(f, unhanded, leavesSave);
        timed ||= !unhanded && f.error === undefined && f.mtime_ns !== undefined;
      } else if (f.type === "update") {
        if (!timed) this.tab.authorityVersion = f.version;
        this.serverDirty = true;
        this.handedUnwritten = true;
        unhanded = true;
      }
    }
  }

  private closeSocket(): void {
    // The frames held on the socket that goes are never taken over its
    // snapshot (`takeHeldFramesWord`).
    this.takeHeldFramesWord();
    this.endNoFileWait();
    const w = this.ws;
    this.ws = null;
    if (!w) return;
    // Defuse before close so a queued onclose can't fire after a newer
    // socket already took over.
    w.onopen = null;
    w.onclose = null;
    w.onerror = null;
    w.onmessage = null;
    try {
      w.close();
    } catch {
      // Already closed; that is what we wanted.
    }
  }

  // ---- frames ------------------------------------------------------------

  private onFrame(f: ServerFrame): void {
    if (this.answerWait !== null) {
      this.onFrameAfterRelease(f);
      return;
    }
    // While the board follows a move, an answer that says where its file is
    // not, or that the phase is to be dialed again, is the follow's. The old
    // path's word that its file is gone ends the follow, and is taken below as
    // any session takes it. Its refusal of the attach stops the session for
    // good, as any such refusal does, but the follow goes on: the record reads
    // the old path itself, holding every classic write until that read says
    // the file is gone or the record proves where it is.
    if (this.record.follow !== null && f.type !== "snapshot" && f.type !== "moved") {
      const verdict = judgeBoardAnswer(this.record.follow, this.attempt(), f);
      if (verdict?.kind === "absent" && f.type === "error" && f.reason === "attach-failed") {
        this.attachRefused = !this.pushInFlight;
        this.handFollowToRecord(true);
        return;
      }
      if (verdict?.kind === "absent") {
        this.record.follow = null;
        endFollowLine(this.tab);
      } else if (verdict !== null) {
        this.takeFollowVerdict(verdict);
        return;
      }
    }
    // A scene frame that follows a first snapshot kept for its file is of the
    // scene that snapshot opens. Taken now, it would be laid under that
    // snapshot once the wait's bound takes it, and the board and the tab
    // would go back to the snapshot's scene, version and file time. It waits
    // behind the snapshot in its order. A frame that ends the wait or the
    // socket is read at once.
    if (this.noFileSnapshot !== null &&
        (f.type === "update" || f.type === "flush" || f.type === "conflict" || f.type === "cursor" || f.type === "cursor-gone")) {
      this.noFileDeferred.push(f);
      return;
    }
    switch (f.type) {
      case "moved":
        this.onMoved(f);
        return;
      case "snapshot":
        this.onSnapshot(f);
        return;
      case "update":
        this.onUpdate(f);
        return;
      case "retry-push":
        this.retryPush(f.replace);
        return;
      case "push-ok":
        this.tab.authorityVersion = f.version;
        // The authority writes the file after its debounce, so a push that
        // changed the scene leaves it dirty until the next flush frame. A
        // frame that says the push changed nothing, or does not say, leaves
        // the flag as it was: nothing is written after it, and a save held
        // on it would wait out its bound and fall back to the classic PUT.
        if (f.changed === true) this.serverDirty = this.ownPushUnflushed = true;
        this.pushInFlight = false;
        // The authority holds the appState its push sent, and the ack is its
        // answer for the claim that appState carried. A claim that a key
        // joined since is another and stands.
        const paysOwed = this.unacked?.appState != null && this.owedAppStateVersion !== null && f.version >= this.owedAppStateVersion;
        if (this.unacked?.appState != null) {
          this.shadowAppState = this.unacked.appState;
          this.shadowAppStateVersion = f.version;
        }
        // The keys it carried show on the board at the authority's values.
        for (const key of Object.keys(this.unacked?.claim ?? {})) this.maskedAppStateKeys.delete(key);
        if (this.unacked?.claim != null && this.unacked.claim === this.appStateClaim) {
          this.narrowAppStateClaim(null);
        }
        this.unacked = null;
        this.pumpQueue();
        // A hand owed to a frame at or before the ack's version is made here.
        // That frame came while this push was on the wire and handed the
        // board nothing (`onUpdate`), and the push need not send what the
        // board shows: one composed over the authority's appState sends the
        // authority's value for a key the board was handed at this window's
        // and a retirement ended. The hand is made after the queue's turn, so
        // it is the scene's appState as it stands then (`sceneAppState`),
        // whether the push that waited went out or is held for a resolution's
        // request: the acked appState, or the one the push that went out
        // composed over it, with the claims of a push still held and of this
        // window laid over it.
        if (paysOwed) {
          // The board takes it in place of its own (`noteOffer`).
          this.offeredAppState = null;
          if (this.canvasAdopted) this.binding?.applyUpdate({ elements: [], appState: this.sceneAppState() });
          this.owedAppStateVersion = null;
        }
        this.confirmSaved();
        this.checkFlushWaiters();
        return;
      case "cursor":
        this.cursors.set(f.id, {
          w: f.w,
          x: f.x,
          y: f.y,
          tool: f.tool,
          selected: f.selected,
        });
        this.binding?.collaboratorsChanged();
        this.mirror();
        return;
      case "cursor-gone":
        this.cursors.delete(f.id);
        this.binding?.collaboratorsChanged();
        this.mirror();
        return;
      case "flush":
        this.onFlush(f);
        return;
      case "removed":
        this.fileWent();
        return;
      case "error": {
        console.warn("[chan] scene session error", this.path, f.reason, f.message);
        // The authority let its file go and refuses a push by that name: the
        // file is gone, whether or not `removed` reached this socket before
        // the refusal's close. `fileWent` settles the push, whose strokes
        // are the tab's unsaved scene.
        if (f.reason === "removed") {
          this.fileWent();
          // The server closes the socket after its refusal. Where the word
          // is held for the page's own move, the session lets go of the
          // socket itself and dials nothing until that move has ended: a dial
          // now would find no file at the path the move is taking away.
          if (this.removedHeld) this.closeSocket();
          return;
        }
        if (this.optIn !== null && f.reason !== undefined && BOARD_STOP_REASONS.has(f.reason)) {
          this.stopOnRecord();
          return;
        }
        const permanent = f.reason !== undefined && PERMANENT_ERROR_REASONS.has(f.reason);
        const pushOut = this.pushInFlight;
        // A refusal of the push on the wire is its answer: the server applied
        // none of it. The socket the server is closing is let go first, so
        // nothing more goes out on it. The push's elements and files go back
        // to the board, which offers them to the next snapshot's session, and
        // the push is settled, so no push in doubt holds a save, Save here's
        // included. A refusal the session outlives dials again, as the close
        // would have.
        if (pushOut && f.reason !== undefined && PUSH_REFUSAL_REASONS.has(f.reason)) {
          this.refusePush();
          if (!permanent) {
            this.onSocketClosed();
            return;
          }
        }
        if (permanent) {
          // The stop reads whether the authority holds anything unwritten
          // (`settleMarkAtEnd`), the frames held on this socket included
          // (`takeHeldFramesWord`). With no push on the wire the refusal
          // answers the attach.
          this.takeHeldFramesWord();
          this.attachRefused = !pushOut;
          if (this.record.follow !== null) {
            this.handFollowToRecord(false);
          } else {
            this.stopRetrying();
            this.degrade();
          }
          // An attach refused for good can be one that found no file. Only
          // the tab of this session's life is checked: a tab reopened under
          // its id is another life, which asks about its file itself.
          if (f.reason === "attach-failed" && this.liveTab !== null) checkFileAfterRefusedAttach(this.tabId, this.path, this.holder());
        }
        // The server closes the socket after an error frame; transient
        // reasons recover through the reconnect + snapshot path.
        return;
      }
      case "conflict":
        // The conflict's disk side moved; its start and end come otherwise.
        if (f.active) this.conflictDisk = { mtimeNs: f.disk_mtime_ns ?? null, side: f.disk_side };
        return;
      case "closed":
        // Registry-initiated teardown (storage reset, shutdown): stop
        // for good, classic behaviors resume. No session of the server's is
        // left to write what this one took (`settleMarkAtEnd`). The frames
        // held on this socket are read before the stop reads whether the
        // authority holds anything unwritten (`takeHeldFramesWord`).
        this.takeHeldFramesWord();
        this.closedByServer = true;
        this.stopRetrying();
        this.setStatus("off");
        this.releaseUnaccepted();
        this.clearPushInFlight("unresolved");
        this.queued = null;
        this.closeSocket();
        return;
    }
  }

  private onSnapshot(f: Extract<ServerFrame, { type: "snapshot" }>, deferred: readonly ServerFrame[] = []): void {
    // The server fans a later snapshot on a socket that had its own when a
    // conflict's resolution leaves the scene unchanged or overwrites the
    // disk. A push this window sent on that socket and the server has not
    // acked is read after it, applied after it and acked on the same socket,
    // so a later snapshot ends none of them: they stay claimed and their parts
    // stay in the scene over the snapshot's but for an element the authority
    // keeps against them.
    //
    // The same holds for an appState a push on the wire sends: the authority
    // holds it once the push is applied, so the board keeps what it shows
    // and is handed none. With none on the wire, the board is handed the
    // snapshot's appState with the keys of this window's claim laid over it,
    // whichever snapshot this is: a push still queued sends its appState
    // over the snapshot's, and a claim no push carries is pushed once the
    // snapshot has been applied.
    const later = this.ws !== null && this.snapshotSocket === this.ws;
    if (!later && this.optIn !== null && !this.takesBoardEcho(f)) return;
    // A socket's first snapshot from an authority that holds no file
    // (`holdsNoFile`) carries the scene that authority let go when its file
    // went, which no file and no record holds, and `removed` follows it. A
    // clean drawing's scene is the one its base names, which a file held when
    // the tab named it (Save here's write, a load's or a resolution's
    // install). A board that holds changes of its own would push them after
    // the replay: chan-server refuses a push into such a session, and a
    // server of the previous release takes it and writes the file again,
    // which nobody chose over the deletion. So the session takes
    // nothing of that snapshot: the board keeps its scene and the tab its
    // tokens, and the socket still counts as having no snapshot, so nothing
    // is replayed to a board and nothing is pushed, a stroke made meanwhile
    // included. The `removed` that follows marks the tab missing, where Save
    // here is the person's choice to write the file again, and a later
    // snapshot is taken as the socket's first. chan-server says `removed` at
    // once, so the wait for it is bounded as a dead channel's is: an
    // authority that has not said it by then let no file go (it holds one
    // whose time no token carries), and this snapshot is taken as the
    // socket's first then, on a socket still open.
    if (!later && holdsNoFile(f) && this.noFileSnapshot !== f) {
      // Kept for the bound below: an authority that has said no `removed` by
      // then let no file go, and on a socket still open its snapshot is the
      // socket's first. Frames held behind an earlier one on this socket are
      // never taken over it:
      // what they say of the file is read first (`takeHeldFramesWord`).
      this.takeHeldFramesWord();
      this.endNoFileWait();
      this.noFileSnapshot = f;
      const socket = this.ws;
      this.noFileTimer = setTimeout(() => {
        this.noFileTimer = null;
        // A socket the server is closing takes no snapshot: the one held
        // stays, and so do the frames behind it, whose word its close reads
        // (`onSocketClosed`); the next socket's snapshot is the first.
        if (this.ws === socket && socket?.readyState !== WebSocket.OPEN) return;
        // The frames held behind the snapshot are taken after it. Where the
        // socket went they were read as it went (`takeHeldFramesWord`).
        const deferred = this.noFileDeferred;
        this.noFileDeferred = [];
        if (this.ws === socket && this.noFileSnapshot === f) {
          // The snapshot and the frames held behind it are taken as one
          // frame is: the waits are read once the last of them is in.
          this.settleCheckDepth += 1;
          try {
            this.onSnapshot(f, deferred);
          } finally {
            this.settleCheckDepth -= 1;
          }
          this.checkSettleWaiters();
        }
        this.noFileSnapshot = null;
      }, SCENE_FLUSH_TIMEOUT_MS);
      return;
    }
    // A snapshot that ends the wait for one kept for its file takes its
    // place: the frames held behind that one are never taken over it, so
    // what they say of the file is read first (`takeHeldFramesWord`), and
    // where the session takes this snapshot, its file time, version and
    // dirtiness go over theirs. A bound board is handed it where it is laid
    // below, in this task, and mirrors it at a later render, so a Save waiting
    // on its flush is not failed by the read: it would name this snapshot's
    // file time and version over a buffer the board has not mirrored the
    // snapshot into yet.
    this.takeHeldFramesWord(true);
    this.endNoFileWait();
    if (!later && this.record.follow !== null && !this.settleFollow(f)) return;
    this.shadowElements = new Map();
    for (const el of f.elements) this.foldIntoShadow(el);
    this.shadowAppState = f.appState;
    this.shadowAppStateVersion = f.version;
    this.shadowFiles = f.files;
    this.snapshotSocket = this.ws;
    this.tab.authorityVersion = f.version;
    // A push in doubt that a socket's first snapshot settles may have landed
    // in what the authority holds unwritten; the snapshot cannot tell it from
    // another writer's change.
    let pushWasInDoubt = false;
    if (later) {
      for (const push of [this.unacked, this.queued]) {
        if (push === null) continue;
        // What the shadow holds before a queued push's parts is this
        // snapshot's now, with the push on the wire laid over it.
        if (push === this.queued) {
          push.shadowed = undefined;
          this.noteShadowed(push, [...push.elements.values()], push.files ?? undefined);
        }
        // The authority applies the push after this snapshot, so the scene
        // keeps the snapshot's element wherever the authority keeps it.
        for (const el of push.elements.values()) {
          const stored = this.shadowElements.get(el.id as string);
          if (stored === undefined || !storedElementWins(stored, el)) this.foldIntoShadow(el);
        }
        if (push.files !== null) this.shadowFiles = { ...this.shadowFiles, ...push.files };
      }
    } else {
      // A socket's first snapshot opens a fresh sync epoch: a push still
      // claimed was sent on an earlier socket and is never acked on this
      // one. Hand its elements and files back before dropping them;
      // `applySnapshot` below marks those the authority holds, so only those
      // it lacks are offered again.
      pushWasInDoubt = this.pushInFlight || this.pushOutcomeUnresolved || this.tab.unresolvedLivePush === true;
      this.releaseUnaccepted();
      this.clearPushInFlight("unresolved");
      this.pushOutcomeUnresolved = this.unboundClaims !== null;
      this.tab.unresolvedLivePush = this.pushOutcomeUnresolved;
      // A push left in doubt has a known outcome from here, and the board
      // offers again what this snapshot lacks. The save line says what is
      // still unconfirmed while the tab's unsaved mark stands, the server's
      // write, and no longer that a push has not been confirmed.
      if (!this.pushOutcomeUnresolved && this.tab.saveError === UNRESOLVED_LIVE_PUSH_REASON) {
        this.tab.saveError = this.tab.unresolvedLiveSave === true ? DOC_SAVE_SENTENCES.waitingForDisk : null;
      }
      this.queued = null;
    }
    this.serverDirty = f.dirty;
    this.handedUnwritten = f.dirty;
    if (!f.dirty) this.endOwnPushUnflushed();
    else if (pushWasInDoubt) this.ownPushUnflushed = true;
    if (!f.dirty) this.retireUnboundRefusal();
    this.stampMtime(f.mtime_ns ?? null);
    // A conflicted authority's token and size are those of its last flush,
    // not of the disk the conflict found.
    if (!f.conflicted) noteSavedStat(this.path, f.mtime_ns, f.size);
    // Every snapshot says whether the authority holds a disk conflict, a
    // socket's first and the one the authority sends every attachment once
    // an Overwrite of the disk resolved it alike, and names the disk file's
    // time a conflict holds. The tab's conflict mark, which the conflict's
    // question and the resolve route key on, follows it either way, over
    // what a read or an earlier snapshot left.
    this.shadowConflicted = f.conflicted === true;
    this.conflictDisk = this.shadowConflicted && f.conflict_disk_mtime_ns !== undefined
      ? { mtimeNs: f.conflict_disk_mtime_ns, side: f.conflict_disk_side }
      : undefined;
    this.tab.diskConflicted = this.shadowConflicted;
    this.cursors.clear();
    for (const c of f.cursors) {
      this.cursors.set(c.id, { w: c.w, x: c.x, y: c.y, tool: c.tool, selected: c.selected });
    }
    this.mirror();
    // The scene's appState laid here pays a hand owed to a frame past it
    // (`reconcileRetiredOverlay`): a later frame that moves the authority's
    // appState names the new one, which is read as any update's is.
    if (this.wireAppState() === null) this.owedAppStateVersion = null;
    if (this.binding) {
      this.replayToBinding(
        this.binding,
        f.elements,
        this.wireAppState() !== null ? undefined : this.sceneAppState(),
        f.files,
      );
    }
    // Bound or not: a board bound later is replayed this appState too.
    if (this.wireAppState() === null) this.maskOverlay();
    // The frames held behind a snapshot kept for its file came after it on
    // this socket, so they are taken over it in their order, and the board
    // offers what it holds once the last is in (below), so that this
    // window's offers go over the scene they made. With a Save waiting, the
    // promotion and each frame would have the board offer over the scene as
    // it stands then (`checkFlushWaiters`), and with that appState on the
    // wire the later frames' appState would stay off the board: from the
    // promotion to the last frame it offers nothing. A frame that let the
    // socket go ends the rest.
    if (deferred.length > 0) this.replayingHeldFrames = true;
    try {
      this.promoteIfChannelUp();
      const replayedOn = this.ws;
      for (const frame of deferred) {
        if (this.ws !== replayedOn) break;
        this.onFrame(frame);
      }
    } finally {
      this.replayingHeldFrames = false;
    }
    // Locally-newer elements survive the canvas reconciliation and must
    // reach the authority (offline-edit and reattach cases). This runs
    // AFTER the promotion because `pushScene` refuses to send while the
    // session is degraded, and a snapshot landing on a degraded session is
    // exactly the reattach this rescue exists for.
    this.binding?.flushPendingLocal();
    this.finishDeferredReplay();
    this.offerAppStateClaim();
    this.endMarkWhereWritten();
    this.checkFlushWaiters();
  }

  /// End the tab's unsaved mark at a snapshot that says the file holds the
  /// scene the tab shows. No flush follows a clean snapshot, so the mark an
  /// earlier session's end left (a rename over changes the server had not
  /// written, a push lost with its socket) would stand on a board whose
  /// authority says everything is written. The snapshot says so where it is
  /// clean and names the file's time, and it says it of the tab's scene only
  /// where a bound board took it and holds nothing past it: what the board
  /// held beyond the snapshot went out in the push the replay was followed
  /// by, or is still the board's, and the mark then waits for that push's
  /// flush. A session with no board speaks for no buffer, and one that is not
  /// attached owns no mark.
  private endMarkWhereWritten(): void {
    if (this.status !== "attached" || this.binding === null) return;
    if (this.serverDirty || this.tab.savedMtimeNs == null) return;
    if (!this.allLocalConfirmed() || this.tab.content !== this.tab.saved) return;
    clearUnresolvedLiveSave(this.tab);
  }

  private onUpdate(f: Extract<ServerFrame, { type: "update" }>): void {
    this.tab.authorityVersion = f.version;
    // The authority applies a push after every update it fanned before the
    // push arrived, and replaces its appState with the push's. So while an
    // appState of this window's is on the wire, this update's stays out of
    // the scene and off the board, which keeps its own. With none on the
    // wire, the update's is the authority's: the board is handed it with the
    // keys of this window's claim laid over it, and a push still queued
    // sends its appState over it.
    const taken = f.appState !== undefined && this.wireAppState() === null;
    // With none of this window's on the wire, the appState held is the
    // authority's at this version, an update that names none included.
    if (this.wireAppState() === null) this.shadowAppStateVersion = f.version;
    // A retirement left the board the scene's appState owed to the frame at
    // its version (`reconcileRetiredOverlay`): the first update at or past
    // that version hands it, whether or not it names an appState.
    const owed = this.wireAppState() === null && this.owedAppStateVersion !== null && f.version >= this.owedAppStateVersion;
    if (owed) this.owedAppStateVersion = null;
    for (const el of f.elements) this.foldIntoShadow(el);
    if (taken) {
      this.shadowAppState = f.appState!;
      // The board takes it in place of its own (`noteOffer`).
      this.offeredAppState = null;
      this.maskOverlay();
    } else if (owed) {
      this.offeredAppState = null;
    }
    if (f.files !== undefined) this.shadowFiles = { ...this.shadowFiles, ...f.files };
    this.serverDirty = true;
    this.handedUnwritten = true;
    this.binding?.applyUpdate({
      elements: f.elements,
      appState: taken || owed ? this.sceneAppState() : undefined,
      files: f.files,
    });
    this.checkFlushWaiters();
  }

  /// `overUnhanded`: the flush came after an update the board was never
  /// handed (`takeHeldFramesWord`), so the buffer lacks a change the
  /// authority holds, which the file it names may hold too. It says whether
  /// the authority holds anything unwritten, and its error, but gives no
  /// file time and ends neither that change's hold on the buffer
  /// (`handedUnwritten`) nor the tab's unsaved mark.
  ///
  /// `leavesSave`: the flush was held behind a snapshot kept for its file,
  /// and is read as a later snapshot on the socket takes that one's place
  /// (`takeHeldFramesWord`); a flush replayed over the kept one is read
  /// alike (`replayingHeldFrames`). A bound board is handed the later
  /// snapshot where it is laid, after the flush, if the session takes it,
  /// and the kept one where it is laid, before the promotion and so before
  /// the flush, with each replayed update in its order; with no board bound
  /// nothing is handed. A board mirrors a change into the buffer only at a
  /// render it schedules for a later task, and a Save failed here would
  /// write that buffer at once, naming the file time and version of a
  /// change it lacks. So an error fails no Save waiting on the board's flush
  /// here: it is answered later, by the snapshot's own reading of the waits,
  /// a later frame, a change of the session's state or the Save's bound.
  private onFlush(f: Extract<ServerFrame, { type: "flush" }>, overUnhanded = false, leavesSave = false): void {
    if (f.error !== undefined) {
      // Repeated flush failure server-side, or a close of the session over a
      // scene its file does not hold (`closed` follows); a session that stays
      // alive keeps the content in memory and on every client, so the board
      // stays and the save line says the file lacks it. A pending save falls
      // back through the degrade path, here, or is answered later where the
      // flush was held behind a snapshot kept for its file and is read as a
      // later snapshot takes that one's place, or is replayed over it
      // (`leavesSave`, `replayingHeldFrames`). The server holds changes it
      // could not write, whatever the page last heard of its dirty flag.
      // Where a board has adopted this session's scene the tab's buffer
      // mirrors them and reads saved at each ack, so the tab is marked
      // unsaved, whether or not a save waits, as a document's is: it keeps
      // its recovery record and its close saves or asks, until a flush or a
      // snapshot says the scene is written or the files route takes a save.
      // A tab no board mirrored holds none of those changes, and marked
      // unsaved it would be a classic write's to put over the authority's
      // scene: it has the line alone.
      this.flushError = `the server could not write it (${f.error})`;
      if (f.dirty) this.serverDirty = true;
      if (this.boardAdopted) withholdLiveSave(this.tab, this.flushError);
      else this.tab.saveError = this.flushError;
      if (leavesSave || this.replayingHeldFrames) return;
      for (const w of this.flushWaiters.splice(0)) {
        clearTimeout(w.timer);
        w.resolve(false);
      }
      return;
    }
    if (this.flushError !== null && this.tab.saveError === this.flushError) {
      this.tab.saveError = null;
    }
    this.flushError = null;
    this.serverDirty = f.dirty;
    if (!f.dirty) {
      if (!overUnhanded) this.handedUnwritten = false;
      this.endOwnPushUnflushed();
    }
    if (f.mtime_ns !== undefined && !overUnhanded) {
      this.stampMtime(f.mtime_ns);
      noteSavedStat(this.path, f.mtime_ns, f.size);
    }
    if (!this.serverDirty && !this.handedUnwritten && !this.pushOutcomeUnresolved &&
        this.allLocalConfirmed() && this.tab.content === this.tab.saved) {
      clearUnresolvedLiveSave(this.tab);
    }
    this.checkFlushWaiters();
  }

  // ---- state mirroring -------------------------------------------------

  /// Promote to `attached` whenever the snapshot is absorbed and the
  /// channel is genuinely up. Deliberately not keyed on the CURRENT
  /// status so a degraded session whose background retry lands a
  /// snapshot heals.
  private promoteIfChannelUp(): void {
    if (this.retryStopped) return;
    if (this.ws === null || this.ws.readyState !== WebSocket.OPEN) return;
    if (!this.haveSnapshot) return;
    this.setStatus("attached");
  }

  /// Stamp the authority's flush mtime as the tab's CAS token; this is
  /// what makes a later degradation CAS-correct.
  private stampMtime(mtimeNs: string | null): void {
    this.tab.savedMtimeNs = mtimeNs;
    if (mtimeNs === null) {
      this.tab.savedMtime = null;
      return;
    }
    const n = Number(mtimeNs);
    this.tab.savedMtime = Number.isFinite(n) ? n / 1e9 : null;
  }

  private setStatus(s: DocSyncStatus): void {
    if (this.status === s) return;
    this.status = s;
    this.mirror();
    this.checkFlushWaiters();
  }

  private mirror(): void {
    setTabDocState(this.tab, { state: this.status, peers: this.peers() });
    this.checkSettleWaiters();
  }

  /// Nothing of this window's is queued, waits for a canvas or stands as an
  /// appState claim.
  private nothingClaimed(): boolean {
    return this.queued === null && this.unboundClaims === null && this.appStateClaim === null;
  }

  /// Ack-based saved semantics: with nothing local on the wire, queued,
  /// claimed or not yet handed over, the buffer holds no change of this
  /// window's that the authority has not acknowledged. It can still lag the
  /// authority, by a peer's edit the canvas's flush has not mirrored yet.
  private confirmSaved(): void {
    if (!this.allLocalConfirmed()) return;
    this.tab.saved = this.tab.content;
  }

  private allLocalConfirmed(): boolean {
    if (this.pushInFlight || !this.nothingClaimed()) return false;
    return !(this.binding?.hasPendingLocal() ?? false);
  }

  private checkFlushWaiters(): void {
    this.checkSettleWaiters();
    if (this.flushWaiters.length === 0) return;
    if (!this.ownsSaves()) {
      // Degraded/off mid-wait: resolve false so the save falls back to
      // the classic path instead of timing out.
      for (const w of this.flushWaiters.splice(0)) {
        clearTimeout(w.timer);
        w.resolve(false);
      }
      return;
    }
    if (this.status !== "attached") return;
    // Frames held behind a snapshot kept for its file are taken as one: the
    // waits are read once the last is in (`onSnapshot`), not over each. Until
    // then the board offers nothing and no Save is answered: the snapshot is
    // clean at its promotion, and a held update, dirty flush or flush error
    // read after it says the scene is not written.
    if (this.replayingHeldFrames) return;
    if (!this.allLocalConfirmed() || this.serverDirty) {
      this.binding?.flushPendingLocal();
      this.offerAppStateClaim();
      return;
    }
    for (const w of this.flushWaiters.splice(0)) {
      clearTimeout(w.timer);
      w.resolve(true);
    }
  }

  /// Repaint collaborator name flags after a roster change (names
  /// resolve through the session roster; a rename swaps flag text).
  notifyRosterChanged(): void {
    this.binding?.collaboratorsChanged();
  }

  // ---- teardown --------------------------------------------------------

  private destroy(untilAnswered = false): void {
    // A board that leaves for Source keeps this socket for its push on the
    // wire, and for the flush that writes a push already acked where the
    // authority has not written it yet: a flush the page does not hear leaves
    // the tab naming the file's time from before it, which a save from Source
    // names and the server meets as another program's change. The latter only
    // where what the flush writes is in the buffer: the board adopted this
    // session's scene and made each change the authority has not written
    // (`handedUnwritten`). A buffer that lacks one would be written over it by
    // a save naming the flush's time, and the save is asked instead. A board
    // that follows a move keeps no socket: the follow's socket is a lookup or
    // a probe, which the record dials again itself, and one socket carries
    // the board's id at a time. A session of a closed life keeps none: a tab
    // reopened under its id, which lets it go as it leaves for Source, is
    // another life, and the push says nothing of that tab's save, close or
    // base.
    //
    // A session let go takes nothing of a first snapshot kept for its file
    // or of the frames held behind it (below). What their flushes and
    // updates say of the file is read, and decides whether the socket stays
    // (`takeHeldFramesWord`).
    this.takeHeldFramesWord();
    const flushOfOwnPush = this.serverDirty && this.boardAdopted && !this.handedUnwritten;
    const awaitAnswer = untilAnswered && this.record.follow === null && (this.pushInFlight || flushOfOwnPush) &&
      this.liveTab !== null && this.ws !== null && this.ws.readyState === WebSocket.OPEN;
    this.settleMarkAtEnd();
    this.closedByUs = true;
    this.disposeWake?.();
    this.disposeWake = null;
    // A socket kept for its push's answer still hears that the transport it
    // rides was replaced (`endAnswerWait` lets go of it).
    if (!awaitAnswer) this.stopHearingReplacement();
    if (this.releaseTimer !== null) clearTimeout(this.releaseTimer);
    this.releaseTimer = null;
    this.clearReconnectTimer();
    this.clearAttachTimer();
    this.clearCursorTimer();
    for (const w of this.flushWaiters.splice(0)) {
      clearTimeout(w.timer);
      w.resolve(false);
    }
    const wireClaimRevs = this.unacked?.claimRevs ?? null;
    this.releaseUnaccepted();
    // What this session still claims, appState keys and elements and files
    // no board took, passes to the next session of the tab life through its
    // record, and only there.
    this.record.appStateClaim = this.appStateClaim;
    this.record.unboundClaims = this.unboundClaims;
    if (awaitAnswer) {
      // The socket stays for the push's answer alone: a first snapshot held
      // for the no-file rule's wait is never taken by a session let go, so
      // its bound must not run once the tab has none. The snapshot itself
      // stays held until the socket goes (`endAnswerWait`), so the socket
      // still counts as answered (`attempt`) for a move on its way heard on
      // it meanwhile, which the life's record then follows.
      if (this.noFileTimer !== null) clearTimeout(this.noFileTimer);
      this.noFileTimer = null;
      this.awaitAnswerAfterRelease(wireClaimRevs);
    } else {
      this.clearPushInFlight("unresolved");
      this.closeSocket();
      this.handOnOwnPush();
    }
    this.binding = null;
    this.cursors.clear();
    // A session let go takes no frame of the scene, those held behind a
    // snapshot kept for its file included: a socket kept for the push's
    // answer reads that answer alone.
    this.noFileDeferred = [];
    this.retireUnboundRefusal();
    registry.delete(this.tabId);
    registryRevision = ++registryMoves;
    setTabDocState(this.tab, null);
    this.checkSettleWaiters();
    // The board left for Source, or its canvas went for longer than the
    // linger, in the middle of a follow: the record finishes it.
    followOnRecord(this.record);
  }

  /// A push of this window's that changed the scene and that the authority
  /// has not said it wrote is not known to be in the file after this
  /// session's end either. Its tab keeps the protection, with no unsaved
  /// mark: the authority writes it. A rename leaves it at a path the tab is
  /// no longer on, which the end marks for itself (`settleMarkAtEnd`).
  private handOnOwnPush(): void {
    if (this.ownPushUnflushed && !this.leavingPath && this.liveTab !== null) {
      unflushedAfterRelease.add(this.tabId);
    }
  }

  /// A release at once whose board leaves for Source with this window's
  /// push on the wire. The tab is let go now: it has no session in the
  /// registry, no status, and nothing of the socket's frames reaches it but
  /// that push's answer. The socket stays, within SCENE_RELEASE_ANSWER_MS,
  /// for the answer and, where the push changed the scene, the flush that
  /// writes it, so the text typed in Source is saved once it is in.
  ///
  /// Meanwhile the tab's save waits, with nothing on its save line: a
  /// classic write while the push may still land after it would be undone by
  /// it. The answer ends the wait, and the push's ack and the flush after it
  /// stamp the tab with the version and the file time its write must name,
  /// over what the release left only and only where no other writer's frame
  /// came on the socket, whose change the buffer lacks. Nor where the board
  /// was handed another writer's change the authority has not written
  /// (`handedUnwritten`): the board puts a handed change in the buffer only
  /// at the render it schedules for a later task, so a board that left in
  /// between left a buffer without it, and a save naming the flush's time
  /// would write over that change with nothing said. The save names what the
  /// tab had then, and is asked; so is one whose buffer already holds the
  /// change, as the safe side of not knowing which. A refusal, or the
  /// session's word that the file went, answers the push too, and stamps
  /// nothing. With no answer within the bound, or a socket that closes
  /// first, the push stays in doubt, as at a release with no wait, and the
  /// save is held with its line.
  ///
  /// A push acked before the release has its answer, and the tab names the
  /// version that ack gave: the wait is for the flush alone, which stamps the
  /// file time under the same guards. With no flush within the bound the save
  /// goes naming the time the tab had, which the server meets as the write
  /// conflict, and the person is asked.
  ///
  /// The claim went to the record at the release, the keys that push carries
  /// included (`claimRevs`, the revision of each as the push went out): its
  /// ack retires those still at that revision there, or on the session of
  /// the life that took the claim from the record since.
  private awaitAnswerAfterRelease(claimRevs: ReadonlyMap<string, number> | null): void {
    const tab = this.tab;
    const acked = !this.pushInFlight;
    this.pushInFlight = false;
    for (const w of this.pushSettleWaiters.splice(0)) {
      clearTimeout(w.timer);
      w.resolve("unresolved");
    }
    tab.unresolvedLivePush = true;
    releasedAwaitingAnswer.get(this.tabId)?.endAnswerWait(true);
    // The registry move `destroy` makes next moves `registryRevision` for
    // this entry too.
    releasedAwaitingAnswer.set(this.tabId, this);
    this.answerWait = {
      timer: setTimeout(() => this.endAnswerWait(), SCENE_RELEASE_ANSWER_MS),
      version: tab.authorityVersion,
      mtimeNs: tab.savedMtimeNs,
      answered: acked,
      stamped: acked,
      heardOther: this.handedUnwritten,
      echoed: false,
      forgotten: false,
      superseded: false,
      claimRevs: acked ? null : claimRevs,
    };
  }

  /// Whether this released session's wait speaks for its tab: no session
  /// has taken the tab since, whose first snapshot judges the push, whether
  /// or not it still holds the tab, and no later release waits for a push
  /// of its own.
  private speaksForTab(): boolean {
    return this.answerWait?.superseded !== true && !registry.has(this.tabId) &&
      releasedAwaitingAnswer.get(this.tabId) === this;
  }

  private onFrameAfterRelease(f: ServerFrame): void {
    const wait = this.answerWait!;
    // A socket that opted in is still the board's word on its tab while the
    // wait speaks for it, and the hold lifted at the wait's end lets the
    // text typed in Source go to the path the socket dialed. So the board's
    // terminal answers are read here first, as a live session reads them: a
    // refusal of the id, or a first snapshot that does not echo the id and
    // the path dialed, stops the board for the life before the wait ends, and
    // no write goes to a path nothing bound. A first snapshot that echoes
    // both is the socket's answer, as on a live socket, though nothing of it
    // is taken: a move on its way heard after it is followed (`echoed`). A
    // wait that no longer speaks for its tab reads neither: the session that
    // took the tab reads its own sockets.
    if (this.optIn !== null && this.speaksForTab()) {
      const refused = f.type === "error" && f.reason !== undefined && BOARD_STOP_REASONS.has(f.reason);
      const first = f.type === "snapshot" && this.snapshotSocket !== this.ws && this.noFileSnapshot === null && !wait.echoed;
      const unechoed = first && (f.client !== this.optIn.client || f.path !== this.optIn.path);
      if (refused || unechoed) {
        this.endAnswerWait();
        stopRecord(this.record);
        return;
      }
      if (first) wait.echoed = true;
    }
    switch (f.type) {
      case "retry-push": {
        if (wait.answered) return;
        // Only a changed buffer keeps the refused edit unsaved on its own.
        // A pick the board never mirrored still needs the save hold.
        const tab = liveFileTabById(this.tabId);
        wait.answered = tab !== null && tab.content !== tab.saved;
        this.endAnswerWait();
        return;
      }
      case "push-ok": {
        if (wait.answered) return;
        wait.answered = true;
        // The authority holds the appState the push sent, as at a live ack.
        if (wait.claimRevs !== null) retireAckedAppState(this.record, wait.claimRevs);
        const taker = registry.get(this.tabId);
        if (wait.claimRevs !== null && taker?.isOfRecord(this.record) === true) taker.retireAckedClaim(wait.claimRevs, f.version);
        if (f.changed === true && !wait.forgotten && this.speaksForTab()) this.ownPushUnflushed = true;
        const tab = liveFileTabById(this.tabId);
        if (tab !== null && !wait.heardOther && this.speaksForTab() && tab.authorityVersion === wait.version) {
          tab.authorityVersion = f.version;
          wait.stamped = true;
        }
        if (f.changed !== true || !wait.stamped) this.endAnswerWait();
        return;
      }
      case "flush": {
        // A flush heard on a socket that no longer speaks for the tab may
        // predate a push a later session of the tab made, which it does not
        // say is written.
        if (f.error === undefined && !f.dirty && this.speaksForTab()) this.endOwnPushUnflushed();
        if (!wait.answered) return;
        const tab = liveFileTabById(this.tabId);
        if (f.error === undefined && !f.dirty && f.mtime_ns !== undefined && wait.stamped && !wait.heardOther &&
            tab !== null && this.speaksForTab() && tab.savedMtimeNs === wait.mtimeNs) {
          this.stampMtime(f.mtime_ns);
          noteSavedStat(this.path, f.mtime_ns, f.size);
        }
        if (f.error !== undefined || !f.dirty) this.endAnswerWait();
        return;
      }
      case "update":
      case "snapshot":
      case "conflict":
        wait.heardOther = true;
        return;
      case "removed":
        wait.answered = true;
        this.endAnswerWait();
        return;
      case "error":
        if (!wait.answered && f.reason !== undefined && PUSH_REFUSAL_REASONS.has(f.reason)) {
          wait.answered = true;
          this.endAnswerWait();
        }
        return;
      case "closed":
        this.endAnswerWait();
        return;
      case "moved": {
        // Word of a move of the file this socket dialed, read as any socket of
        // the board's reads it. The wait ends with the socket, and the life's
        // record follows the move on a socket of its own, so the text typed in
        // Source goes to no path the file may have left. A wait that no longer
        // speaks for its tab only ends: a session took the tab since, which
        // reads the move on sockets of its own, and starts no follow or stop
        // under it. A first snapshot that echoed the board after the release
        // answered the socket (`echoed`), as a held one did before it.
        if (this.optIn === null) return;
        if (!this.speaksForTab()) {
          this.endAnswerWait();
          return;
        }
        const attempt = this.attempt();
        const verdict = judgeBoardAnswer(this.record.follow, wait.echoed ? { ...attempt, answered: true } : attempt, f)!;
        let stops = verdict.kind === "stop";
        if (verdict.kind === "redial" && this.record.follow === null) this.startFollow("provisional");
        if (verdict.kind === "hop") stops = !hopBoardFollow(this.record, this.record.follow ?? this.startFollow("none"), verdict);
        this.endAnswerWait();
        if (stops) stopRecord(this.record);
        else followOnRecord(this.record);
        return;
      }
      default:
        return;
    }
  }

  /// End a release's wait for its push's answer, and let the socket go.
  /// Where the wait speaks for its tab, an answered push lifts the hold on
  /// the tab's save; an unanswered one leaves the push in doubt and the save
  /// held, unless a load or an answer gave the tab another base since, of
  /// which the push says nothing, or the tab is back on its board with text
  /// typed in Source, whose write meets the server as `writeSourceText`
  /// says and is asked for now. A wait a later release superseded
  /// (`superseded`) speaks for nothing.
  endAnswerWait(superseded = false): void {
    const wait = this.answerWait;
    if (wait === null) return;
    const speaks = !superseded && this.speaksForTab();
    this.answerWait = null;
    clearTimeout(wait.timer);
    this.stopHearingReplacement();
    this.closeSocket();
    if (releasedAwaitingAnswer.get(this.tabId) === this) {
      releasedAwaitingAnswer.delete(this.tabId);
      registryRevision = ++registryMoves;
    }
    const tab = liveFileTabById(this.tabId);
    if (speaks && tab !== null) {
      const backWithText = sourceTextUnwritten.has(this.tabId);
      const rebased = tab.authorityVersion !== wait.version || tab.savedMtimeNs !== wait.mtimeNs;
      if (wait.answered || backWithText || rebased) liftReleaseHold(tab);
      else withholdUnresolvedLiveSave(tab);
      // A wait that ends with no flush of the push's change, by its bound, a
      // write error or the socket's end, leaves that change where it was.
      this.handOnOwnPush();
      if (backWithText) writeSourceText(this.tabId);
    }
    this.checkSettleWaiters();
  }

  private stopHearingReplacement(): void {
    this.disposeTransportReplaced?.();
    this.disposeTransportReplaced = null;
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
  }

  private clearAttachTimer(): void {
    if (this.attachTimer !== null) clearTimeout(this.attachTimer);
    this.attachTimer = null;
  }

  private clearCursorTimer(): void {
    if (this.cursorTimer !== null) clearTimeout(this.cursorTimer);
    this.cursorTimer = null;
  }
}

// ---- a board's follow on its record ----------------------------------------

/// Carry `record`'s follow on the record's own socket where no session of
/// the life carries it (`carriesFollowOf`): none is live, as after a switch
/// to Source, a remount past the linger, or a session that stopped retrying,
/// and the tab of the life is still open. Nothing where there is no follow,
/// the board stopped, or the record's socket already carries it. `refused`
/// says the session's socket was just refused the attach at the follow's
/// phase, which the record checks first (`checkRefusal`).
function followOnRecord(record: BoardRecord, refused = false): void {
  if (record.follow === null || record.stopped || record.own !== null || record.client === null) return;
  if (tabOfRecord(record) === null || registry.get(record.tabId)?.carriesFollowOf(record) === true) return;
  record.own = new RecordFollow(record, refused);
}

/// Whether `record`'s life holds work of this window's while its follow is
/// on the record's socket, as a session's board does
/// (`SceneSession.holdsWork`): a claim the record keeps (an appState key, or
/// elements and files no board took), work a session of the life still
/// registered for the tab holds, a push in doubt, or text that differs from
/// the tab's saved text. A session that stopped retrying keeps its claims
/// until its end hands them to the record, and they are the life's work all
/// the same.
function recordHoldsWork(record: BoardRecord): boolean {
  if (record.appStateClaim !== null || record.unboundClaims !== null) return true;
  const session = registry.get(record.tabId);
  if (session?.isOfRecord(record) === true && session.holdsWork()) return true;
  const tab = tabOfRecord(record);
  return tab !== null && (tab.unresolvedLivePush === true || tab.content !== tab.saved);
}

/// The stop of a board with no live session to take it (`stopOnRecord`): the
/// record keeps it for the life, the follow ends, the record's socket closes,
/// and the tab reads unsaved with the stopped line, its text there to
/// download.
function stopRecord(record: BoardRecord): void {
  record.stopped = true;
  record.follow = null;
  record.own?.close();
  const tab = tabOfRecord(record);
  if (tab !== null) withholdLiveSave(tab, BOARD_STOPPED_REASON);
}

/// `record`'s follow ended on the record's socket, at the address a snapshot
/// proved, or left behind by a rename the page followed: the hold it kept is
/// gone with its line, and text the tab holds unsaved is written where the
/// tab now is, by the write that waited (`writeSourceText`), which keeps its
/// version and conflict checks. A session that owns the tab's saves writes
/// it its own way.
function followEnded(record: BoardRecord): void {
  const tab = tabOfRecord(record);
  if (tab === null) return;
  endFollowLine(tab);
  if (tab.content !== tab.saved && liveRegistrySession(tab.id)?.ownsSaves() !== true) writeSourceText(tab.id);
}

/// A board's follow carried on by its tab life's record while no session of
/// the life is live. It dials the follow's phase on one socket of its own,
/// with the board's id and `resume=1`, or opting in to nothing once the life
/// runs as a legacy board, and sends nothing at all on it: no
/// push, no cursor, no answer to a replace's challenge. It reads that socket
/// by the board's rules (`judgeBoardAnswer`, and the echo of the id and the
/// dialed path a first snapshot must carry, but for an older server's at a
/// work-free life no server admitted, `onSnapshot`), so the follow finishes
/// with no writer: a snapshot at the path the tab is at ends it there, and one at a
/// destination moves the tab there in one turn (`followTabToPath`), nothing
/// applied either way (`settle`). A first snapshot that holds no file proves
/// nothing until no `removed` followed it within the no-file rule's bound
/// (`holdsNoFile`), and the file's absence is read as the board reads it
/// (`absent`, `checkRefusal`). A dial that brings no frame in time, a busy
/// path, the server's close and its `closed` dial the phase again in backoff,
/// never a read of the file. A session the life takes meanwhile takes the
/// follow over, and this socket, its timers and a read it waits on go first
/// (`acquireSceneSession`), so one socket carries the id at a time.
class RecordFollow {
  private ws: WebSocket | null = null;
  /// The path the current socket dialed: the follow's phase target then.
  private dialedPath = "";
  private sawFrame = false;
  /// The frames past the hello the current socket has brought.
  private answers = 0;
  /// Whether a snapshot on the current socket echoed the board's id at the
  /// path it dialed, one held for the no-file rule's wait included
  /// (`onSnapshot`).
  private echoedOnSocket = false;
  private backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  /// Holds the first-frame timer, then the post-hello snapshot timer, or the
  /// bound on a refusal's read (`checkRefusal`).
  private attachTimer: ReturnType<typeof setTimeout> | null = null;
  /// A first snapshot that holds no file, kept while the record waits for the
  /// `removed` that follows such a snapshot, and the bound on that wait.
  private noFileSnapshot: Extract<ServerFrame, { type: "snapshot" }> | null = null;
  private noFileTimer: ReturnType<typeof setTimeout> | null = null;
  /// Counts the record's attempts, each dial and each read of a refusal, and
  /// the close: an answer of an attempt that is no longer the current one is
  /// of no attempt the record makes.
  private attempts = 0;
  /// The old path said its file went, by a `removed` or a refused attach,
  /// while a move this page asked for still held the tab with the board as
  /// the record holds it (`heldByOwnMoveWith`): the word is that move's own,
  /// and the record keeps its follow with no socket open until the move's
  /// entry is released and asks again (`askAgain`).
  private absenceHeld = false;

  constructor(private readonly record: BoardRecord, refused: boolean) {
    // A refusal the session heard is read first. Otherwise the first dial
    // waits a backoff step, as a session's redial after its socket closed
    // does.
    if (refused) this.checkRefusal(record.follow!.target);
    else this.redial();
  }

  /// Let the socket, every timer and a read it waits on go: a session takes
  /// the follow, the follow ended, or the life did.
  close(): void {
    this.attempts += 1;
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
    this.clearAttachTimer();
    this.closeSocket();
    if (this.record.own === this) this.record.own = null;
  }

  /// End the current socket's attempt and dial the follow's phase in backoff.
  private redial(): void {
    this.closeSocket();
    this.clearAttachTimer();
    const delay = this.backoffMs;
    this.backoffMs = Math.min(this.backoffMs * 2, WS_RECONNECT_BACKOFF_MAX_MS);
    this.reconnectTimer = setTimeout(() => this.dial(), delay);
  }

  private dial(): void {
    this.reconnectTimer = null;
    const record = this.record;
    if (!followIsCurrent(record)) {
      this.leave();
      return;
    }
    // A word held for a move of the page's waits for its entry's release,
    // which asks again; a tab the move took elsewhere has left the follow.
    if (this.absenceHeld && heldByOwnMoveWith(record.tabId, this.holder())) {
      this.redial();
      return;
    }
    this.absenceHeld = false;
    if (clientDetached()) return;
    this.attempts += 1;
    this.sawFrame = false;
    this.answers = 0;
    this.echoedOnSocket = false;
    const path = record.follow!.target;
    let ws: WebSocket;
    try {
      // A legacy life's dials opt in to nothing, as its sessions' do
      // (`boardDial`): the older server it runs under binds no id.
      ws = createSocket(sceneWsUrl(path, record.legacy ? undefined : { client: record.client!, resume: true }));
    } catch {
      this.redial();
      return;
    }
    this.ws = ws;
    this.dialedPath = path;
    this.attachTimer = setTimeout(() => this.redial(), SCENE_ATTACH_TIMEOUT_MS);
    ws.onmessage = (m) => this.onMessage(ws, m);
    ws.onclose = () => {
      if (ws === this.ws) this.redial();
    };
    ws.onerror = () => {
      // onclose follows; nothing to do here.
    };
  }

  private onMessage(ws: WebSocket, m: MessageEvent): void {
    if (ws !== this.ws) return;
    let f: ServerFrame;
    try {
      f = JSON.parse(m.data as string) as ServerFrame;
    } catch {
      return;
    }
    if (!this.sawFrame) {
      this.sawFrame = true;
      this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
      // A slow attach is no failed dial: the hello ends the attach bound, and
      // the snapshot has the session's bound after it.
      if (f.type === "hello") {
        this.clearAttachTimer();
        this.attachTimer = setTimeout(() => this.redial(), SCENE_SNAPSHOT_TIMEOUT_MS);
      }
    }
    if (f.type === "hello") return;
    // Only the snapshot, or an answer that ends the attempt (which lets the
    // bound go itself), ends the bound. A frame the follow does not read, a
    // peer's pointer or update or a replace's challenge, leaves the socket
    // waiting under it, so one that never brings its snapshot is dialed
    // again. The no-file rule bounds its own wait.
    if (f.type === "snapshot") this.clearAttachTimer();
    this.answers += 1;
    this.onFrame(f);
  }

  /// The current socket as its answers are read. Its first snapshot ends the
  /// follow, so none was ever taken, but one held for the no-file rule's wait
  /// (`onSnapshot`) passed its echo on this socket, so the socket counts as
  /// answered: a move on its way heard during that wait has the record dial
  /// the phase again, the held snapshot let go with the socket.
  private attempt(): BoardAttempt {
    return { path: this.dialedPath, client: this.record.client, firstAnswer: this.answers === 1, answered: this.noFileSnapshot !== null };
  }

  private onFrame(f: ServerFrame): void {
    const record = this.record;
    if (!followIsCurrent(record)) {
      this.leave();
      return;
    }
    if (f.type === "snapshot") {
      this.onSnapshot(f);
      return;
    }
    if (f.type === "closed") {
      this.redial();
      return;
    }
    // A refusal of the id stops the board, and so does a scene too large to
    // attach, which no dial of the record's ever reads.
    if (f.type === "error" && f.reason !== undefined &&
        (BOARD_STOP_REASONS.has(f.reason) || (f.reason !== "attach-failed" && PERMANENT_ERROR_REASONS.has(f.reason)))) {
      stopRecord(record);
      return;
    }
    // A refused attach may be one that found no file, which the record reads
    // for itself before it takes the refusal as anything.
    if (f.type === "error" && f.reason === "attach-failed") {
      this.checkRefusal(this.dialedPath);
      return;
    }
    // A legacy life opted in to no move frames, so a `moved` is no word of
    // a move for it, as a session with no opt-in reads none
    // (`SceneSession.onMoved`).
    if (f.type === "moved" && record.legacy) return;
    const verdict = judgeBoardAnswer(record.follow, this.attempt(), f);
    if (verdict !== null) this.take(verdict);
  }

  private take(verdict: BoardFollowVerdict): void {
    const record = this.record;
    switch (verdict.kind) {
      case "hop":
        if (!hopBoardFollow(record, record.follow!, verdict)) {
          stopRecord(record);
          return;
        }
        this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
        this.redial();
        return;
      case "stop":
        stopRecord(record);
        return;
      case "absent":
        this.absentAtOldPath();
        return;
      case "redial":
        this.redial();
        return;
      case "abort":
      case "commit":
        return;
    }
  }

  /// The board as the record holds it: the session of the record's life
  /// still registered for the tab, one that stopped retrying and handed the
  /// follow here, or none, and the life's client id (`heldByOwnMoveWith`).
  /// A session of another life under the tab's id is none of the record's.
  /// A move's entry that captured that session holds what the record hears
  /// for it, as it holds what the session heard; one that captured another
  /// session holds none of it.
  private holder(): BoardHolder {
    const session = registry.get(this.record.tabId);
    return { session: session?.isOfRecord(this.record) === true ? session : null, client: this.record.client };
  }

  /// Whether a word that the file went from the old path is held for a move
  /// of this page's that still holds the tab with the board as the record
  /// holds it (`heldByOwnMoveWith`), whose own rename leaves no file there:
  /// the socket goes, and nothing is dialed until the move's entry is
  /// released (`askAgain`).
  private holdsAbsence(): boolean {
    if (!heldByOwnMoveWith(this.record.tabId, this.holder())) return false;
    this.absenceHeld = true;
    this.redial();
    return true;
  }

  /// The old path said its file went: the tab is missing it (`absent`),
  /// unless the word is held for a move of this page's (`holdsAbsence`).
  private absentAtOldPath(): void {
    if (!this.holdsAbsence()) this.absent();
  }

  /// The entry of the move that held this record's word that the file went
  /// was released with the tab where it was (`entryReleased`): the record
  /// asks again, by a dial now, which a tab the move took elsewhere ends.
  askAgain(): void {
    if (!this.absenceHeld) return;
    this.absenceHeld = false;
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    this.dial();
  }

  /// A first snapshot on the record's socket. One that echoes the board's id
  /// and names the path dialed is the server's word for the board, and the
  /// life counts as admitted from that snapshot on, one held for the no-file
  /// rule's wait included. One that echoes nothing and names the path
  /// dialed is an older server's, which binds no id: a life no server
  /// admitted, whose board holds no work, runs as a legacy board from here
  /// on, as at a session's first snapshot (`takesBoardEcho`), and admits
  /// nothing (`takesLegacy`). Any other snapshot stops the board. One from an
  /// authority that holds no file (`holdsNoFile`) is the scene a server
  /// keeps once its file went, which says `removed` after it, so it proves
  /// nothing until the no-file rule's bound has passed with no `removed`: a
  /// file whose time no token carries. Then one at the path the tab is at
  /// proves the file there, and one at a destination proves the move.
  ///
  /// During that wait the next snapshot on the socket is read here too. Once
  /// the socket echoed the id, one that names no id at the path dialed is
  /// the snapshot a resolution in any window fans to every socket of the
  /// file, and it is read in the held snapshot's place; another id or
  /// another path is judged as a first.
  private onSnapshot(f: Extract<ServerFrame, { type: "snapshot" }>): void {
    const record = this.record;
    const fanned = this.echoedOnSocket && f.client === undefined && f.path === this.dialedPath;
    if (!fanned && (f.client !== record.client || f.path !== this.dialedPath) && !this.takesLegacy(f)) {
      stopRecord(record);
      return;
    }
    if (f.client === record.client && f.path === this.dialedPath) this.echoedOnSocket = true;
    // The echo is the server's binding of the id, as a session's first
    // snapshot's is (`takesBoardEcho`), whether the scene holds a file or
    // not: a session the life takes during the no-file wait resumes the id,
    // and only the proof of the file and the path it publishes wait.
    if (f.client === record.client && f.path === this.dialedPath) record.admitted = true;
    if (holdsNoFile(f) && this.noFileSnapshot !== f) {
      this.endNoFileWait();
      this.noFileSnapshot = f;
      const socket = this.ws;
      this.noFileTimer = setTimeout(() => {
        this.noFileTimer = null;
        if (this.ws !== socket || this.noFileSnapshot !== f) return;
        if (followIsCurrent(record)) this.onSnapshot(f);
        else this.leave();
      }, SCENE_FLUSH_TIMEOUT_MS);
      return;
    }
    this.endNoFileWait();
    // An older server's snapshot answers the follow and binds no id.
    if (record.legacy) {
      this.settle(judgeBoardAnswer(record.follow, this.attempt(), f)?.kind === "commit");
      return;
    }
    const verdict = judgeBoardAnswer(record.follow, this.attempt(), f);
    this.settle(verdict?.kind === "commit");
  }

  /// Whether `f`, a first snapshot that does not echo the board's id at the
  /// path dialed, is an older server's the life runs under: it echoes
  /// nothing and names the path dialed, and the life is already a legacy one
  /// or is one no server admitted whose board holds no work
  /// (`recordHoldsWork`), as a move's answer that names no items leaves it
  /// (`moveHinted`). Such a snapshot makes the life a legacy one.
  private takesLegacy(f: Extract<ServerFrame, { type: "snapshot" }>): boolean {
    const record = this.record;
    if (f.client !== undefined || f.path !== this.dialedPath) return false;
    if (!record.legacy && (record.admitted || recordHoldsWork(record))) return false;
    record.legacy = true;
    return true;
  }

  /// The follow's phase target `target` refused the attach. The record reads
  /// the file there itself, as the board's check of a refusal does, bound to
  /// this attempt, the target, the address the tab is at and its rename
  /// count: the tab names the old path all along, and only a probe proves
  /// the destination, so the read is of the target and never of the tab's
  /// path. Only a current 404 says the file is not there: at the old path the
  /// file is gone from where the tab is (`absent`); at a destination the
  /// probe proved nothing there, which stops the board with the tab where it
  /// is. Any other answer, one that comes after the attempt, the target,
  /// the tab's address or its count changed, after a load of the tab began
  /// (`tabLoadOf`), which read the file itself, after a load already
  /// reading as the read went out installed its text (`tabInstalledLoadOf`),
  /// or after a resolution's answer replaced the tab's buffer with the text
  /// the person chose (`tabBufferReplacementsOf`), as a Reload of a
  /// conflicted tab does through the resolve route,
  /// proves nothing, and the phase is dialed again in backoff. So does a read with no answer within the
  /// attach bound: the attempt passes, and an answer that comes later is of
  /// none.
  private checkRefusal(target: string): void {
    const record = this.record;
    const follow = record.follow!;
    // A refusal at the old path under a move of the page's that holds the
    // board as the record holds it is left unread, as a session's is.
    if (follow.phase === "old-path" && this.holdsAbsence()) return;
    const tab = tabOfRecord(record)!;
    const address = tab.path;
    const renames = renamesFollowed(tab.id);
    const loads = tabLoadOf(tab.id);
    const installed = tabInstalledLoadOf(tab.id);
    const replaced = tabBufferReplacementsOf(tab.id);
    this.closeSocket();
    this.clearAttachTimer();
    const attempt = ++this.attempts;
    this.attachTimer = setTimeout(() => {
      this.attempts += 1;
      this.redial();
    }, SCENE_ATTACH_TIMEOUT_MS);
    void api.read(target).then(() => false, (e: unknown) => isMissingFileError(e)).then((gone) => {
      if (attempt !== this.attempts || record.own !== this) return;
      this.clearAttachTimer();
      const now = tabOfRecord(record);
      const current = record.follow === follow && follow.target === target && now !== null && now.path === address &&
        renamesFollowed(now.id) === renames && tabLoadOf(now.id) === loads;
      // A Reload begun before the read went out counts as the same load, and may have installed the file's text since.
      const reloaded = now !== null && tabInstalledLoadOf(now.id) !== installed;
      // A resolution's install through the resolve route, a Reload's or an Overwrite's, runs no load at all: its answer replaced the buffer.
      const resolved = now !== null && tabBufferReplacementsOf(now.id) !== replaced;
      if (!gone || !current || reloaded || resolved) this.redial();
      else if (follow.phase === "probe") stopRecord(record);
      else this.absentAtOldPath();
    });
  }

  /// The follow proved the file gone from the path the tab is at: a `removed`
  /// within the no-file bound, or a refusal whose read found no file there.
  /// The follow ends and the record's socket closes. The tab is missing its
  /// file as a session that hears its file went marks it (`fileWent`), its
  /// tokens of that file dropped, with the board's claims on the record and
  /// the tab's text kept, and nothing is written for it: every automatic
  /// write stays held while the tab is missing its file in the spell this
  /// mark is in, until the person's Save here, which writes the file again,
  /// lands or a load replaces the text (`BoardRecord.absent`).
  private absent(): void {
    const record = this.record;
    this.close();
    record.follow = null;
    const tab = tabOfRecord(record);
    if (tab === null) return;
    endFollowLine(tab);
    tab.savedMtimeNs = null;
    tab.savedMtime = null;
    tab.authorityVersion = null;
    markTabFileMissing(tab.id);
    record.absent = { spell: missingSpellOf(tab.id), path: tab.path, renames: renamesFollowed(tab.id), pushLifted: false };
  }

  /// End the follow at the address the snapshot proved, applying nothing of
  /// it: a move publishes the tab's path, rename count, caret and missing
  /// mark in one turn, as a session's rekey does, and the session the life
  /// takes later dials the proved address with the record's id, `resume=1`
  /// and its claims.
  private settle(moved: boolean): void {
    const record = this.record;
    const follow = record.follow!;
    this.close();
    record.follow = null;
    if (moved) followTabToPath(record.tabId, record.lifetime, follow.from, follow.target);
    followEnded(record);
  }

  /// The tab left the follow behind, by a rename the page followed or its
  /// close: the follow ends with nothing published. A move's answer that
  /// finds the follow so left ends it here before the board looks its file
  /// up again (`moveHinted`).
  leave(): void {
    this.close();
    this.record.follow = null;
    followEnded(this.record);
  }

  private clearAttachTimer(): void {
    if (this.attachTimer !== null) clearTimeout(this.attachTimer);
    this.attachTimer = null;
  }

  private endNoFileWait(): void {
    if (this.noFileTimer !== null) clearTimeout(this.noFileTimer);
    this.noFileTimer = null;
    this.noFileSnapshot = null;
  }

  private closeSocket(): void {
    this.endNoFileWait();
    const w = this.ws;
    this.ws = null;
    if (!w) return;
    w.onopen = null;
    w.onclose = null;
    w.onerror = null;
    w.onmessage = null;
    try {
      w.close();
    } catch {
      // Already closed; that is what we wanted.
    }
  }
}

// ---- registry --------------------------------------------------------------

/// Acquire (or re-acquire within the release linger) the scene session
/// for `tab`. Returns null when scene sync is off, unsupported, or the
/// buffer is over the size gate; the caller then simply has no session
/// and the classic paths run.
export function acquireSceneSession(tab: FileTab): SceneSession | null {
  if (!sceneSyncEnabled()) return null;
  // A tab the layout closed takes no session, whoever asks for one.
  if (draftHoldsClosedFileTab(tab.id)) return null;
  // Only a session of this tab's life is taken back. One of an earlier life
  // under the same id, left to its linger by a close and reopened inside
  // it, holds that closed life's record, its stop and its id included. It
  // goes at once, before anything below refuses this life a session, so it
  // answers nothing for this tab while the tab has no session of its own,
  // and its end writes nothing into this life's tab (`SceneSession.liveTab`).
  // A session of this life always finds its life's record, which only a
  // later life of the tab drops (`dropEndedBoardRecords`).
  const lifeRecord = boardRecords.get(tab.tabLifetimeId);
  let existing = registry.get(tab.id);
  if (existing !== undefined && (lifeRecord === undefined || !existing.isOfRecord(lifeRecord))) {
    existing.release({ immediate: true });
    existing = undefined;
  }
  // A drawing back on its board with text typed in Source takes none until a
  // write of that text lands (`sceneBoardBack`).
  if (sourceTextUnwritten.has(tab.id)) {
    if (tab.content !== tab.saved) return null;
    sourceTextUnwritten.delete(tab.id);
  }
  // This life's session at the tab's path is taken back, but not one halted
  // by a stop of this life that a chosen Reload has ended: it would never
  // dial again.
  if (existing?.path === tab.path && !existing.outlivedStop()) {
    existing.retain();
    return existing;
  }
  if (isClassicSaveRunning(tab.id)) return null;
  // Size gate read untracked on purpose: eligibility must not re-run
  // the acquire effect per stroke. Growth past the server's byte limit
  // mid-session is rejected loudly by the authority instead.
  if (tab.content.length > SCENE_MAX_LEN) return null;
  if (existing) {
    existing.release({ immediate: true });
  }
  releasedAwaitingAnswer.get(tab.id)?.tabTaken();
  dropEndedBoardRecords(tab.id, tab.tabLifetimeId);
  // The session takes the follow the record carries on: the record's socket
  // and its timers go first, so one socket carries the board's id at a time.
  boardRecords.get(tab.tabLifetimeId)?.own?.close();
  // An absent file's hold that no longer stands ends before the session is
  // made, as a write asked for would end it, so a push of the board's let go
  // for the person's Save here is in doubt again when the session's first
  // snapshot answers it, and no later write takes up a push it answered.
  const record = boardRecords.get(tab.tabLifetimeId);
  if (record !== undefined && record.absent !== null && !absentHoldStands(record)) endAbsence(record, tabOfRecord(record), true);
  const session = new SceneSession(tab);
  registry.set(tab.id, session);
  registryRevision = ++registryMoves;
  // A check a refused attach of an earlier session began speaks no more for the board: this session answers for the file.
  noteBoardTaken(tab.id);
  return session;
}

/// Release the session for `tabId`. Lingers by default (canvas remount);
/// immediate for tab close, rename rekey, and file discard.
export function releaseSceneSession(
  tabId: string,
  opts?: { immediate?: boolean; leavingPath?: boolean; untilAnswered?: boolean },
): void {
  registry.get(tabId)?.release(opts);
}

export function sceneSessionFor(tabId: string): SceneSession | undefined {
  return registry.get(tabId);
}

/// The session registered for `tabId`, unless it is of a tab life that
/// closed while a tab of another life holds the id: left to its release's
/// linger by a close, the tab reopened under the id inside it. Its pushes,
/// its outage, its claims and what its authority has not written are that
/// closed life's, and nothing of it answers for the reopened tab's close,
/// save or file. With no tab holding the id, the session answers as it is.
function liveRegistrySession(tabId: string): SceneSession | undefined {
  const session = registry.get(tabId);
  if (session === undefined || session.isOfLiveTab()) return session;
  return liveFileTabById(tabId) === null ? session : undefined;
}

/// The session a close reads and waits on for `tabId`: the live one, else
/// one released with its push on the wire whose wait still speaks for the
/// tab (`awaitAnswerAfterRelease`).
export function sceneSessionForClose(tabId: string): SceneSession | undefined {
  const live = liveRegistrySession(tabId);
  if (live !== undefined) return live;
  const released = releasedAwaitingAnswer.get(tabId);
  return released?.waitProtectsTab() === true ? released : undefined;
}

/// Roster hook: after a `session_roster` snapshot applies, repaint every
/// bound canvas's collaborator flags.
export function sceneSyncRosterChanged(): void {
  for (const s of registry.values()) s.notifyRosterChanged();
}

/// Test seam: drop every session and reset the module-wide capability
/// latch. Never called in production.
export function resetSceneSyncForTests(): void {
  for (const s of [...registry.values()]) s.release({ immediate: true });
  registry.clear();
  registryRevision = ++registryMoves;
  resolutionsOut.clear();
  for (const record of boardRecords.values()) record.own?.close();
  boardRecords.clear();
  for (const session of [...releasedAwaitingAnswer.values()]) session.endAnswerWait(true);
  releasedAwaitingAnswer.clear();
  unflushedAfterRelease.clear();
  registryRevision = ++registryMoves;
  boardLeftWith.clear();
  sourceTextUnwritten.clear();
  serverSupportsSceneSync = null;
}

// ---- tabs.svelte.ts hooks ---------------------------------------------------
// Registered at module load (FileEditorTab imports this module with the
// canvas); the shared slots are arrays, so doc and scene sessions coexist
// and each delegate answers "classic" for tabs it does not own.

registerLiveSessionKind({
  async save(t: FileTab, _beforeSave?: () => void, saveHere = false) {
    // Only a session of the life the save was asked for answers it: one of
    // another life under the tab's id is not the tab's writer.
    const session = liveRegistrySession(t.id);
    if (!session || !session.isOfLifetime(t.tabLifetimeId)) return "classic";
    // A board that follows a move, or that stopped for its tab's life, has
    // no classic write either, whatever state its session is in, and its
    // save line says why at once: a flush of a follow's session proves
    // nothing of the file the tab is at. A file the follow found gone holds
    // every write but the person's Save here, a session still registered
    // for the tab (a stopped one, or one inside its release's linger)
    // included.
    if (session.refusesClassicWrite(saveHere)) return "refused";
    // A session that has stopped owning saves leaves the buffer a bound
    // canvas mirrored to the classic write, and still holds one no canvas
    // wrote.
    if (!session.ownsSaves()) return session.refusesFallback() ? "refused" : "classic";
    if (await session.flush()) return "saved";
    // A release resolves the wait too. A session that is gone answers for
    // nothing on the tab: it writes no reason and mirrors no status, and
    // whatever released it owns the tab's next save.
    if (registry.get(t.id) !== session) return "refused";
    // A hold the board's life took while the flush waited, as a stop for
    // the life does, refuses the write and says why on the save line, so
    // the unbound fallback, asked once the canvas unbound or the session
    // was left to its release's linger, puts no line of its own in place.
    if (session.refusesClassicWrite(saveHere) || session.refusesFallback()) return "refused";
    // While the session holds its pushes the buffer goes no other way. With
    // a resolution's request for the path out, a classic write of it would
    // carry what was held to the server ahead of the resolution, as the push
    // would have. With the server's word held that the file went as the
    // page's own move took the path away, it would go to the path the file
    // has left. The session stays as it is, and its board sends when the
    // answer is in or the move has ended.
    if (session.holdsPushes()) return "refused";
    session.degrade();
    // Degrade stops new pushes. Only an ack of every queued push permits
    // a classic PUT; the finite wait can end with that fallback withheld.
    await session.awaitPushSettled();
    return session.fallbackSettlement() === "settled" ? "degraded" : "unresolved";
  },
  release(tabId: string, immediate: boolean, leavingPath?: boolean) {
    releaseSceneSession(tabId, { immediate, leavingPath });
  },
  resolving(path: string, out: boolean) {
    resolutionOutAt(path, out);
  },
  savePaused(tabId: string) {
    return liveRegistrySession(tabId)?.isOutagePaused() ?? false;
  },
  unflushed(tabId: string) {
    return liveRegistrySession(tabId)?.hasUnflushedState() ?? false;
  },
  // A release's wait for its push's answer or flush keeps the tab protected
  // while it runs, until a session takes the tab or its text is written or
  // replaced (`waitProtectsTab`), and an ended session's push the authority
  // had not written keeps it until its clearing event
  // (`unflushedAfterRelease`).
  localUnflushed(tabId: string) {
    void registryRevision;
    if (releasedAwaitingAnswer.get(tabId)?.waitProtectsTab() === true || unflushedAfterRelease.has(tabId)) return true;
    return liveRegistrySession(tabId)?.localUnflushed() ?? false;
  },
  // A classic write of the tab's text, or a resolution's answer, which ends
  // here too, puts the tab's text in the file: a file the board's follow found
  // gone is there again.
  fallbackSaved(tabId: string) {
    const session = liveRegistrySession(tabId);
    session?.filesRouteSaved();
    session?.healAfterFallbackSave();
    forgetReleasedPush(tabId);
    endAbsentHold(tabId);
  },
  // With no session the record holds the life's claims, and the person gave
  // up the scene they were picked on.
  tookDisk(tabId: string) {
    const session = liveRegistrySession(tabId);
    if (session !== undefined) {
      session.tookDisk();
      return;
    }
    const tab = liveFileTabById(tabId);
    const record = tab === null ? undefined : boardRecords.get(tab.tabLifetimeId);
    if (record !== undefined) retireClaims(record, Infinity);
  },
  // Every write of a board tab's text from Source is fenced with its life's
  // claim revision as it goes out, a life with no record excepted: nothing
  // of it is claimed. A record is never made here.
  sourceWriteSent(tabId: string, lifetime: string): SourceWriteFence | null {
    const record = boardRecords.get(lifetime);
    return record === undefined || record.tabId !== tabId ? null : { lifetime, rev: record.claimRev };
  },
  // The write landed, or a session took it and could not write the file
  // (`_outcome`), for the tab, the life, the load, the address and the
  // renames it was sent over: the text the authority holds now represents or
  // supersedes every claim at or below the revision captured at the send,
  // which the record retires before a session of the life is taken again,
  // and so does a session of the life still registered for the tab, which
  // holds claims of its own. The record's revision now is never asked: a
  // claim changed since keeps a revision of its own past the bound, and
  // every other claim retires.
  sourceWriteTaken(token: unknown, _outcome: SourceWriteOutcome) {
    const { lifetime, rev } = token as SourceWriteFence;
    const record = boardRecords.get(lifetime);
    if (record !== undefined) retireClaims(record, rev);
    const session = record === undefined ? undefined : registry.get(record.tabId);
    if (record !== undefined && session?.isOfRecord(record) === true) session.retireCoveredClaims(rev);
  },
  // The record answers with no session too: a board that left for Source,
  // or whose canvas remounts, keeps its life's hold. Each write it holds is
  // asked here, so the tab's save line says why (`boardRefusesClassicWrite`).
  holdsClassicWrite(tabId: string, lifetime: string, saveHere: boolean) {
    const record = boardRecords.get(lifetime);
    return record !== undefined && record.tabId === tabId && boardRefusesClassicWrite(record, saveHere);
  },
  // A load keeps the tab's life and its record; a close ends both. A load,
  // or a Reload's answer from the resolve route, installs the file's text
  // the person chose, which, beside a reopen, is how a stopped board edits
  // live again: the life's next dial mints an id of its own. It also ends
  // the hold of a file the follow found gone.
  bufferEnded(tabId: string) {
    const life = liveFileTabById(tabId)?.tabLifetimeId;
    const record = life === undefined ? undefined : boardRecords.get(life);
    // A session of the stopped life, on its canvas or let go with the
    // linger, is stopped: halted by the stop, or stopped retrying, since a
    // stop marked on the record (`stopRecord`) halts no session. Either
    // way it never dials again, and it goes at once, so the canvas, now or
    // at a remount, takes a fresh session that dials with the id the life
    // mints next. What its end hands on of a push of its own
    // goes with the buffer. It settles the push it left in doubt first, so
    // its end puts no hold on the tab's save for it: the stop closed the
    // push's socket, so no answer can come, and the text the person chose
    // holds nothing of the push.
    if (record?.stopped === true) {
      const session = registry.get(tabId);
      if (session?.isOfRecord(record) === true) {
        session.settleStoppedPush();
        session.release({ immediate: true });
      }
    }
    forgetReleasedPush(tabId);
    endAbsentHold(tabId);
    dropEndedBoardRecords(tabId, life);
    if (record?.stopped === true) {
      record.stopped = false;
      record.client = null;
      record.admitted = false;
    }
  },
  // The board of a tab's life, as a move of the page's captures it: the
  // session of that life registered for the tab, or none, the record's id,
  // whether the life opts in, and whether the handle is the one the tab's
  // current load led to (the first session the life took under it, or none
  // before it took one). A tab whose life has no record holds no board.
  moveHandle(tabId: string): BoardMoveHandle | null {
    const tab = liveFileTabById(tabId);
    const record = tab === null ? undefined : boardRecords.get(tab.tabLifetimeId);
    if (record === undefined) return null;
    const session = liveRegistrySession(tabId) ?? null;
    const first = record.loadSession !== null && record.loadSession.loads === tabLoadOf(tabId) ? record.loadSession.serial : null;
    return { session, client: record.client, opted: record.client !== null && !record.legacy, ofLoad: (session?.serial ?? null) === first };
  },
  boardStopped(tabId: string, lifetime: string) {
    const record = boardRecords.get(lifetime);
    return record !== undefined && record.tabId === tabId && record.stopped;
  },
  // A move's answer may have moved the file of a board it captured as
  // `handle`: the board looks the file up at the path its tab is at, with its
  // id, on the session the handle names where that session still carries
  // the life's follows, else on the record's own socket, which a release's
  // wait for a push's answer lets go of first, so one socket carries the id.
  // A follow already running of the file the tab is at keeps its phase. One
  // the tab has left, by a rename the page followed since, asks about the
  // file at another address: it ends as the record ends such a follow, and
  // the lookup starts afresh at the tab's path, so a hint never stands on a
  // follow that will end with nothing asked. A stopped life, a legacy one or
  // another id starts nothing. True where the lookup runs. The lookup asks
  // the server for the board by the id the move captured, which the server
  // may hold bound to a dial whose first snapshot the board never read, so
  // every dial of the life resumes that id from here (`boardDial`), where
  // the answer may come from a server that binds ids (`binds`). A server
  // whose answer names no items binds none: a first snapshot that echoes
  // nothing, on a session's socket or on the record's own, still runs a
  // work-free board as a legacy one (`takesBoardEcho`,
  // `RecordFollow.takesLegacy`).
  moveHinted(tabId: string, handle: BoardMoveHandle, evidence: MoveEvidence, binds: boolean) {
    const tab = liveFileTabById(tabId);
    const record = tab === null ? undefined : boardRecords.get(tab.tabLifetimeId);
    if (tab === null || record === undefined || record.stopped || record.legacy || record.client === null || record.client !== handle.client) return false;
    const session = liveRegistrySession(tabId);
    if (session !== undefined && session !== handle.session) return false;
    if (binds) record.admitted = true;
    if (session !== undefined && session.carriesFollowOf(record)) {
      session.followOwnMove(evidence);
      return true;
    }
    if (record.follow !== null && !followIsCurrent(record)) record.own?.leave();
    if (record.follow !== null && followIsCurrent(record)) {
      if (evidence === "provisional" && record.follow.evidence === "none") record.follow.evidence = evidence;
      return true;
    }
    record.follow = { from: tab.path, renames: renamesFollowed(tabId), phase: "old-path", target: tab.path, hops: [], evidence };
    releasedAwaitingAnswer.get(tabId)?.endAnswerWait();
    followOnRecord(record);
    return true;
  },
  // A move's answer took the tab of a board it captured as `handle` to the
  // destination by the legacy rekey, which keeps the board's id: the session
  // the host takes there resumes that id, which the server may hold bound
  // to a dial whose first snapshot the board never read (`boardDial`).
  boardRekeyed(tabId: string, handle: BoardMoveHandle) {
    const tab = liveFileTabById(tabId);
    const record = tab === null ? undefined : boardRecords.get(tab.tabLifetimeId);
    if (record !== undefined && !record.stopped && !record.legacy && record.client !== null && record.client === handle.client) record.admitted = true;
  },
  // A move's entry that captured a board as `handle` was released with the
  // tab where it was: a word that the file went, held for that move by the
  // session the handle names, or by the record for that session or for none
  // (a session that stopped retrying hands its follow to the record), is
  // asked again. True where the board goes on asking about its file: the
  // session dialed again, or the life's follow of the file the tab is at
  // still runs (`followIsCurrent`). A follow the tab has left asks nothing
  // about the file at the tab's path and ends at its next step.
  entryReleased(tabId: string, handle: BoardMoveHandle) {
    const session = liveRegistrySession(tabId) ?? null;
    if (session !== handle.session) return false;
    const dialed = session?.ownMoveEnded() === true;
    const tab = liveFileTabById(tabId);
    const record = tab === null ? undefined : boardRecords.get(tab.tabLifetimeId);
    if (record === undefined || record.client !== handle.client) return dialed;
    record.own?.askAgain();
    return dialed || followIsCurrent(record);
  },
  // The file's text the person chose replaced the buffer the claims of that
  // very life were picked on, so none of them is offered again. A session of
  // that life still registered for the tab, as inside its release's linger,
  // holds claims of its own and may have a push on the wire made over that
  // buffer: it gives them up as at a Reload that takes the disk's scene
  // through it (`tookDisk`), so its end hands the record none of them. A
  // newer life under the same tab id keeps its own, and so does its session.
  bufferReplaced(tabId: string, lifetime: string) {
    const record = boardRecords.get(lifetime);
    const session = registry.get(tabId);
    if (record !== undefined && session?.isOfRecord(record) === true) session.tookDisk();
    if (record !== undefined && record.tabId === tabId) retireClaims(record, Infinity);
  },
  diskConflictAt(tabId: string) {
    return liveRegistrySession(tabId)?.diskConflictAt();
  },
  readConflictDisk(path: string, disk: ConflictDisk) {
    for (const session of registry.values()) if (session.path === path) session.heardConflictDisk(disk);
  },
  keptPastReload(tabId: string) {
    return liveRegistrySession(tabId)?.keepsHeardScene() ?? false;
  },
  // A session whose board holds its scene takes an Overwrite's answer: the
  // board's scene and the conflict with the disk are the session's word.
  tookResolution(tabId: string, _answer: ResolvedText, took: ResolutionTook) {
    return liveRegistrySession(tabId)?.takesResolution(took) ?? false;
  },
});
