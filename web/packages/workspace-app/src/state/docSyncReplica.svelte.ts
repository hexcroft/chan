/// The pumps of pumped hubs: what each one runs on (the hub, the document socket and sync route, the close barrier and the resolutions out, recovery copies and spent records, a real clock) and what the tab module asks of them as a live session kind: saves, the classic write gate, close and reload hooks.
///
/// A pump exists only for a load that installed with replica sync on (`replicaSyncOn` in the hub registry). Every member below answers for such a tab alone and defers on every other, so with the flag off nothing here runs: no pump, no socket, no listener and no timer.
///
/// A pump is its tab's one writer: no member hands a save to the classic path, and none writes the tab's text whole. What a pump decides reaches the tab's own fields only as projections for their older readers (the saved text, the save line), never back into the engine. What an explicit Save answered is the tab's own state beside the pump's reading (`replicaSaveOutcome`).

// The document sessions register their live session kind first. Both defer on tabs the other holds, so the order says nothing of who answers.
import "./docSync.svelte";
import { untrack } from "svelte";
import { SvelteMap } from "svelte/reactivity";
import { api, sessionWindowId, type ConflictDisk } from "../api/client";
import { clientHolder } from "../api/clientSession";
import { saveBytesToDownloads } from "../api/desktop";
import { downloadBytes } from "../api/download";
import { errorText } from "../api/errors";
import { onMobileTransportReplaced } from "../api/mobileRecovery";
import { hostRunsTransfer, hostSavesPageBytes } from "../api/nativeVocabulary";
import { createSocket, withTokenQuery } from "../api/transport";
import { installResumeWakeListeners } from "../wakeGap";
import { isLifetimeFrozen, onCloseBarrierMoved } from "./closeBarrier.svelte";
import { basename } from "./format";
import { freshAllocator, numberingAllowed, ownsName, proveSpentHeld, storeCopyNowForTab, wantName } from "./recoveryCopies.svelte";
import type { Mirror } from "./replica/mirror";
import {
  createPump,
  SILENCE_MS,
  type PumpClock,
  type PumpHost,
  type PumpNet,
  type PumpReading,
  type PumpSocket,
  type ReplicaPump,
  type SaveResult,
} from "./replica/pump";
import type { StopReason } from "./replica/replica";
import type { AttachQuery } from "./replica/wire";
import {
  boundPumps,
  configureReplicaSync,
  hubFor,
  pumpFor,
  replicaReading,
  replicaReadingOf,
  replicaSettled,
  type PumpBinding,
} from "./tabDocs.svelte";
import {
  formatSaveErrorLine,
  leavesByOwnMove,
  liveFileTabById,
  registerLiveSessionKind,
  renamesFollowed,
  type FileTab,
} from "./tabs.svelte";

const clock: PumpClock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (id) => clearTimeout(id as ReturnType<typeof setTimeout>),
};

/// The document socket's URL for one attach: the attach's own fields beside the workspace-relative path and the window, with the bearer as `?t=`, since a browser socket sets no header. The holder rides on every socket (`createSocket`).
function attachUrl(path: string, query: AttachQuery): string {
  const params = new URLSearchParams({ path, w: sessionWindowId(), client: query.client });
  if (query.epoch !== undefined) params.set("epoch", query.epoch);
  if (query.version !== undefined) params.set("version", String(query.version));
  if (query.base_sha256 !== undefined) params.set("base_sha256", query.base_sha256);
  if (query.snapshot === 1) params.set("snapshot", "1");
  if (query.mtime_ns !== undefined) params.set("mtime_ns", query.mtime_ns);
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${proto}//${window.location.host}${withTokenQuery(`/api/doc/ws?${params.toString()}`)}`;
}

/// The pump's view of a browser socket. A frame that is not text is none the server sends, and is dropped here.
function pumpSocket(ws: WebSocket): PumpSocket {
  const socket: PumpSocket = {
    send: (text) => ws.send(text),
    close: () => ws.close(),
    onmessage: null,
    onclose: null,
  };
  ws.onmessage = (event: MessageEvent) => {
    if (typeof event.data === "string") socket.onmessage?.(event.data);
  };
  ws.onclose = (event: CloseEvent) => socket.onclose?.(event.code);
  return socket;
}

function netFor(binding: PumpBinding): PumpNet {
  return {
    openSocket: (query) => pumpSocket(createSocket(attachUrl(binding.path, query))),
    postSync: (body, signal) => api.docSync(body, signal),
    syncFields: () => ({ path: binding.path, w: sessionWindowId(), h: clientHolder() }),
  };
}

/// The load a pump serves: its binding, the renames its tab had followed when the pump was made, and the registry's word on whether the binding stands (the pump is still its tab's hub's, under the same load, and the tab is of the same life at the same path).
interface Served {
  readonly binding: PumpBinding;
  readonly renames: number;
  readonly bound: () => boolean;
}

const served = new WeakMap<ReplicaPump, Served>();

/// Whether `pump` still serves the load it was made for: its binding stands and the tab has followed no rename since. A tab renamed away and back stands at its path again, but its pump may have retired while it was away, and its file is the one the second rename moved there.
function stillServes(pump: ReplicaPump): boolean {
  const s = served.get(pump);
  return s !== undefined && untrack(() => s.bound() && renamesFollowed(s.binding.tabId) === s.renames);
}

/// The host of the pump made for `binding`. `kick` reaches that pump once it exists: a name it waited for was granted.
function hostFor(binding: PumpBinding, hub: Mirror, renames: number, hooks: { alive(): boolean; changed(): void }, kick: () => void): PumpHost {
  const lifetime = binding.tabLifetimeId;
  // The text a load reserved to verify a saved file must find there, until the first attach answer settles the check.
  let expected = binding.verify ?? null;
  return {
    replica: () => hub.replica(),
    apply: (step) => hub.applyStep(step),
    drainInput: () => hub.drainInput(),
    // The pump's turns run from sockets, timers and calls; none of them follows the layout or the barrier it reads here.
    alive: () => untrack(() => hooks.alive()),
    // Between a pump's making and its first hold (`followHolds`) this alone keeps it from sending.
    frozen: () => held(binding),
    // Every id the load numbers, attaches or pushes under is a name its lifetime holds: the allocator it leased, a fresh one the registry leases at the last number, or a name taken one at a time for the wait.
    freshClientId: () => untrack(() => freshAllocator(lifetime)),
    owns: (id) => untrack(() => ownsName(lifetime, id)),
    want: (id) => untrack(() => wantName(lifetime, id, kick)),
    numberingAllowed: () => untrack(() => numberingAllowed(lifetime)),
    // A load after Save here may not stand on the file until its first attach answer holds the text it saved, or a question holds both texts: an empty string is a text to verify too.
    verify: () => expected,
    verified: () => {
      expected = null;
    },
    // A spent record is written only under the name it bounds.
    proveSpent: (id, upTo) => untrack(() => proveSpentHeld(lifetime, id, upTo)),
    storeNow: () => untrack(() => storeCopyNowForTab(binding.tabId).stored),
    // The files route's 404 proves only that no file is at the path now. It says the load's file is gone only while the tab is still that load's, at its path, with no rename followed since (the file may have gone and come back by two), and while no move of this page's is taking the path away, whose own rename leaves nothing there. Any other answer is no proof either way.
    probeFile: async (signal: AbortSignal) => {
      const found = await api.probeFile(binding.path, signal);
      if (found !== "absent") return found;
      const holds = untrack(() => hooks.alive() && renamesFollowed(binding.tabId) === renames && !leavesByOwnMove(binding.path));
      return holds ? "absent" : "unknown";
    },
    changed: hooks.changed,
    get maxEditableBytes() {
      return hub.budget;
    },
  };
}

// ---- holds: the close barrier and the resolutions out ---------------------

/// The resolutions out at each path (`resolving`), counted: two can be out at once, and the first to be dealt with leaves the other's hold on.
const resolutionsOut = new Map<string, number>();
/// The pumps frozen here, until a thaw or a retirement here.
const frozenPumps = new WeakSet<ReplicaPump>();

/// Whether something holds the pump of `binding`: the barrier of a close over its tab's life, or a resolution out at its path.
function held(binding: PumpBinding): boolean {
  return untrack(() => isLifetimeFrozen(binding.tabLifetimeId)) || resolutionsOut.has(binding.path);
}

/// Every bound pump follows its holds. The first hold freezes it in the call that took it, so nothing it had issued (a socket, an exchange, a probe, a timer) can apply anything after the close captured the tab or the resolution went out. When the last hold ends it thaws, attaching again under a new generation for the server's word; a pump whose binding no longer stands (a close that removed the tab, a rename that took it off the path) retires instead, since nothing it holds is to be sent from there, and the registry reads it stopped.
function followHolds(): void {
  for (const { binding, pump } of boundPumps()) {
    const hold = held(binding);
    if (hold === frozenPumps.has(pump)) continue;
    if (hold) {
      frozenPumps.add(pump);
      pump.freeze();
      continue;
    }
    frozenPumps.delete(pump);
    if (untrack(() => served.get(pump)?.bound() === true)) pump.thaw();
    else pump.retire();
  }
}

// ---- wakes ----------------------------------------------------------------

let watching = false;
/// When the page last went hidden, while it has not been woken since.
let hiddenAt: number | null = null;

/// Every bound pump is woken on a resume, a persisted pageshow or a return online, and follows its holds at every raise and lower of a close's barrier. Set up with the first pump, so a page that never has one listens to nothing.
function watchOnce(): void {
  if (watching) return;
  watching = true;
  if (typeof document !== "undefined") {
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") hiddenAt ??= Date.now();
    });
  }
  installResumeWakeListeners(() => {
    // A wake with no hidden spell before it is a wall-clock jump or a return online, after which a socket may be dead with no close heard.
    const gapMs = hiddenAt === null ? SILENCE_MS : Date.now() - hiddenAt;
    hiddenAt = null;
    for (const { pump } of boundPumps()) pump.wake({ gapMs, suspended: false });
  });
  onMobileTransportReplaced(() => {
    for (const { pump } of boundPumps()) pump.wake({ gapMs: 0, suspended: true });
  });
  onCloseBarrierMoved(followHolds);
}

/// The pump of `tabId` gives up its transports and attaches again. A resolution's answer arrives while its request holds the pumps at its path (`resolving`), so this only fences what they had issued, and the release of that hold dials once for the server's word since the answer.
function reattach(tabId: string): void {
  pumpFor(tabId)?.wake({ gapMs: SILENCE_MS, suspended: true });
}

// ---- the save line --------------------------------------------------------

const STOP_WORDS: Record<StopReason, string> = {
  "older-server": "the server cannot keep live edits for this file",
  crlf: "the file has Windows line endings",
  moved: "the file moved",
  "version-overflow": "the server cannot record more edits for this file",
};

type HeldResult = Exclude<SaveResult, "saved" | "unproved-concurrent-activity">;

function isHeld(result: SaveResult): result is HeldResult {
  return result !== "saved" && result !== "unproved-concurrent-activity";
}

/// Why a Save of a pumped tab wrote nothing, for the save line (`formatSaveErrorLine` words it).
function heldReason(result: HeldResult, reading: PumpReading | null): string {
  switch (result) {
    case "unsettled":
      return "edits are still waiting for the server";
    case "record-failed":
      return `the server could not record the edits (${reading?.recordFailure ?? "no reason given"})`;
    case "flush-error":
      return `the server could not write it (${reading?.flushError ?? "no reason given"})`;
    case "refused":
      return "the server refused the request";
    case "unavailable":
      return "there is no connection to the server";
    case "unknown":
      return "the server's answer was lost, so the outcome is unknown";
    case "blocked":
      return "a choice, a reset or the size limit holds the edits";
    case "stopped":
      return `live editing stopped: ${STOP_WORDS[reading?.stop ?? "moved"]}`;
    case "missing":
      return "the file is gone";
  }
}

/// The save line of a Save whose final flush found the document dirty with no error: the tab's edits are settled, and something newer reached the document meanwhile, so whether they are on disk is not proved. Not a failure.
const UNPROVED_SAVE_LINE = "Saved. Other edits reached the server meanwhile, so the write to disk is not confirmed.";

/// What the last explicit Save of a pumped tab answered, for its save line.
export interface ReplicaSaveOutcome {
  readonly result: SaveResult;
  /// In the tab's save-line wording; null for a Save that saved.
  readonly line: string | null;
}

/// Held results that name work or a failure the pump's reading also tracks: each ends once the reading turns saved, where what it named is over. Every other result is of the Save's own exchange alone (an answer lost or refused, no transport) or of a stop, and stands beside a saved reading.
const ENDS_WHEN_SAVED: ReadonlySet<SaveResult> = new Set(["unsettled", "blocked", "record-failed", "flush-error"]);

interface Outcome {
  readonly tabId: string;
  readonly pump: ReplicaPump;
  /// T when the Save answered: any change of it ends the outcome.
  readonly text: string;
  /// The reason the tab's own save line holds for its older readers, or null.
  readonly held: string | null;
  readonly shown: ReplicaSaveOutcome;
}

/// The last explicit Save's outcome, by tab life, until something supersedes it: the next Save's start, a change of T, the pump giving up the load, or, for work the reading tracks, the reading turning saved.
const outcomes = new SvelteMap<string, Outcome>();

/// Drops the outcomes of tab lives the layout no longer holds, with the pump and the text each one keeps.
function forgetClosedOutcomes(): void {
  for (const [lifetime, o] of outcomes) {
    if (liveFileTabById(o.tabId)?.tabLifetimeId !== lifetime) outcomes.delete(lifetime);
  }
}

function outcomeStands(tab: FileTab, o: Outcome, reading: PumpReading | null): boolean {
  if (reading === null || (ENDS_WHEN_SAVED.has(o.shown.result) && reading.status === "saved")) return false;
  return stillServes(o.pump) && untrack(() => hubFor(tab.id)?.text()) === o.text;
}

/// The outcome of `tab`'s last explicit Save, from the moment it answers, whatever the reading says, until it is superseded; null where none stands or no pump holds the tab. Reactive: it follows the tab's pump, its text and its reading.
export function replicaSaveOutcome(tab: FileTab): ReplicaSaveOutcome | null {
  const reading = replicaReadingOf(tab);
  const o = outcomes.get(tab.tabLifetimeId);
  return o !== undefined && outcomeStands(tab, o, reading) ? o.shown : null;
}

function recordOutcome(t: FileTab, pump: ReplicaPump, result: SaveResult): void {
  endOutcome(t);
  forgetClosedOutcomes();
  const held = isHeld(result) ? heldReason(result, untrack(() => replicaReadingOf(t))) : null;
  const line = held !== null ? formatSaveErrorLine(held) : result === "unproved-concurrent-activity" ? UNPROVED_SAVE_LINE : null;
  outcomes.set(t.tabLifetimeId, { tabId: t.id, pump, text: untrack(() => hubFor(t.id)?.text() ?? ""), held, shown: { result, line } });
  if (held !== null) t.saveError = held;
}

/// Ends `t`'s outcome, with the line it left on the tab; a line another writer set since stays.
function endOutcome(t: FileTab): void {
  const o = outcomes.get(t.tabLifetimeId);
  if (o === undefined) return;
  outcomes.delete(t.tabLifetimeId);
  if (o.held !== null && t.saveError === o.held) t.saveError = null;
}

/// The tab of `t`'s life the layout holds now, or null once it closed.
function liveTabOfLife(t: FileTab): FileTab | null {
  const now = liveFileTabById(t.id);
  return now !== null && now.tabLifetimeId === t.tabLifetimeId ? now : null;
}

/// The tab's own fields follow its pump's reading, outside every view's update: a Save's outcome that no longer stands ends with its line, and a reading that turned saved projects the tab's text onto its saved text, for every reader that still compares the two. Nothing is written back into the engine.
function project(tabId: string): void {
  untrack(() => {
    forgetClosedOutcomes();
    const live = liveFileTabById(tabId);
    if (live === null) return;
    const reading = replicaReadingOf(live);
    const o = outcomes.get(live.tabLifetimeId);
    if (o !== undefined && !outcomeStands(live, o, reading)) endOutcome(live);
    if (reading?.status === "saved" && live.saved !== live.content) live.saved = live.content;
  });
}

configureReplicaSync({
  create(binding, hub, hooks) {
    watchOnce();
    const renames = untrack(() => renamesFollowed(binding.tabId));
    // A grant can land inside the turn that asked for the name, so the kick it brings runs after that turn.
    let made: ReplicaPump | null = null;
    const pump = createPump(hostFor(binding, hub, renames, hooks, () => queueMicrotask(() => made?.kick())), netFor(binding), clock);
    made = pump;
    served.set(pump, { binding, renames, bound: hooks.alive });
    // The registry binds the pump once this returns. One made while a hold is on is frozen as soon as it is bound; until then its host's `frozen` holds it.
    if (held(binding)) queueMicrotask(followHolds);
    return pump;
  },
  storeNow: (tabId) => untrack(() => storeCopyNowForTab(tabId).stored),
  readingMoved: project,
});

/// The pump of `t`'s life, or undefined where none holds it.
function pumpOfLife(t: FileTab): ReplicaPump | undefined {
  const pump = pumpFor(t.id);
  if (pump === undefined) return undefined;
  return untrack(() => replicaReadingOf(t)) === null ? undefined : pump;
}

registerLiveSessionKind({
  // Explicit Save drains input and asks the pump for its own exchange with a flush. Only a settled, error-free flush answers saved; every other result keeps the save with its reason on the save line, and nothing is written another way.
  //
  // Its start ends what the Save before it answered. Its answer is the tab's only while the tab still has the life, the load and the pump that ran it: a retired pump's answer, or one for a load since replaced, says nothing of the tab now and is dropped. A dirty final flush with no error answers "unproved": a save, whose outcome says it is not proved on disk, and which a caller that reads the file takes as not saved.
  async save(t: FileTab) {
    const pump = pumpOfLife(t);
    if (pump === undefined) return "classic";
    endOutcome(liveTabOfLife(t) ?? t);
    const result = await pump.save();
    const live = liveTabOfLife(t);
    if (live === null || !stillServes(pump)) return "held";
    recordOutcome(live, pump, result);
    return isHeld(result) ? "held" : result === "unproved-concurrent-activity" ? "unproved" : "saved";
  },
  // A pump lets go only when its hub does: never at a view's leaving or a session's release. A rename takes the tab off the pump's path; the pump finds that at its next turn and stops, so its readers hear of it now.
  release(tabId: string, _immediate: boolean, leavingPath?: boolean) {
    if (leavingPath === true) queueMicrotask(() => pumpFor(tabId)?.kick());
  },
  // A resolution's request for `path` is out: the pumps there send nothing until it, and every other one out there, is dealt with, and then attach again for the server's word.
  resolving(path: string, out: boolean) {
    const n = (resolutionsOut.get(path) ?? 0) + (out ? 1 : -1);
    if (n > 0) resolutionsOut.set(path, n);
    else resolutionsOut.delete(path);
    followHolds();
  },
  // The disk side the pump of the tab's life heard its conflict hold, while it holds one: what Overwrite disk names.
  diskConflictAt(tabId: string) {
    return untrack(() => {
      const live = liveFileTabById(tabId);
      return (live === null ? null : replicaReadingOf(live))?.conflictDisk ?? undefined;
    });
  },
  // A read of the path named the side the server's conflict holds now: every pump bound there takes it as its freshest word, while it holds a conflict.
  readConflictDisk(path: string, disk: ConflictDisk) {
    for (const { binding, pump } of boundPumps()) if (binding.path === path) pump.heardConflictDisk(disk);
  },
  // True in every state of a pumped hub, whatever its transport: this one answer keeps the classic debounce, autosave, a close's save, the release rearm, sibling mirroring and Save here from writing the text whole.
  savePaused(tabId: string) {
    return replicaReading(tabId) !== null;
  },
  unflushed(tabId: string) {
    const reading = replicaReading(tabId);
    return reading !== null && (replicaSettled(tabId) !== true || reading.flushError !== null);
  },
  localUnflushed(tabId: string) {
    return replicaSettled(tabId) === false;
  },
  fallbackSaved() {},
  // The resolution's answer is the server's: the pump attaches again and the engine takes what the server holds, never the answer's text over T.
  tookDisk(tabId: string) {
    reattach(tabId);
  },
  tookResolution(tabId: string) {
    if (pumpFor(tabId) === undefined) return false;
    reattach(tabId);
    return true;
  },
  bufferEnded() {},
  heldSaveLine(tabId: string) {
    const live = liveFileTabById(tabId);
    return live === null ? null : outcomes.get(live.tabLifetimeId)?.held ?? null;
  },
});

// ---- the local text -------------------------------------------------------

/// Saves the text a pumped tab holds now, T, as a file: the desktop's Downloads or a browser download, by the cross-shell transfer helper. The server's copy can lack edits a pumped tab holds, so a download of one never reads it. Resolves with why it failed, or null.
export async function downloadReplicaText(tabId: string): Promise<string | null> {
  const tab = liveFileTabById(tabId);
  const hub = hubFor(tabId);
  if (tab === null || hub === undefined || pumpFor(tabId) === undefined) return "the tab holds no live text";
  hub.drainInput();
  const bytes = new TextEncoder().encode(hub.text());
  const filename = basename(tab.path);
  try {
    if (hostRunsTransfer("begin_generated_download")) await saveBytesToDownloads(bytes, filename);
    else if (hostSavesPageBytes()) downloadBytes(bytes, filename, "text/plain");
    else return "not available in the Android app yet";
  } catch (err) {
    return errorText(err);
  }
  return null;
}
