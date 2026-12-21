/// The pumps of pumped hubs: what each one runs on (the hub, the document
/// socket and sync route, the close barrier, recovery copies and spent
/// records, a real clock) and what the tab module asks of them as a live
/// session kind: saves, the classic write gate, close and reload hooks.
///
/// A pump exists only for a load that installed with replica sync on
/// (`replicaSyncOn` in the hub registry). Every member below answers for
/// such a tab alone and defers on every other, so with the flag off nothing
/// here runs: no pump, no socket, no listener and no timer.
///
/// A pump is its tab's one writer: no member hands a save to the classic
/// path, and none writes the tab's text whole. What a pump decides reaches
/// the tab's own fields only as projections for their older readers (the
/// saved text, the save line), never back into the engine.

// The document sessions register their live session kind first. Both defer
// on tabs the other holds, so the order says nothing of who answers.
import "./docSync.svelte";
import { untrack } from "svelte";
import { api, sessionWindowId } from "../api/client";
import { clientHolder } from "../api/clientSession";
import { saveBytesToDownloads } from "../api/desktop";
import { downloadBytes } from "../api/download";
import { errorText } from "../api/errors";
import { onMobileTransportReplaced } from "../api/mobileRecovery";
import { hostRunsTransfer, hostSavesPageBytes } from "../api/nativeVocabulary";
import { createSocket, withTokenQuery } from "../api/transport";
import { installResumeWakeListeners } from "../wakeGap";
import { closeBarrierOp, isLifetimeFrozen } from "./closeBarrier.svelte";
import { basename } from "./format";
import { newUuid } from "./ids";
import { storeCopyNowForTab } from "./recoveryCopies.svelte";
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
import { proveSpent } from "./replica/spent";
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
import { liveFileTabById, registerLiveSessionKind, type FileTab } from "./tabs.svelte";

const clock: PumpClock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (id) => clearTimeout(id as ReturnType<typeof setTimeout>),
};

/// The document socket's URL for one attach: the attach's own fields beside
/// the workspace-relative path and the window, with the bearer as `?t=`, since
/// a browser socket sets no header. The holder rides on every socket
/// (`createSocket`).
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

/// The pump's view of a browser socket. A frame that is not text is none the
/// server sends, and is dropped here.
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

function hostFor(binding: PumpBinding, hub: Mirror, hooks: { alive(): boolean; changed(): void }): PumpHost {
  return {
    replica: () => hub.replica(),
    apply: (step) => hub.applyStep(step),
    drainInput: () => hub.drainInput(),
    // The pump's turns run from sockets, timers and calls; none of them
    // follows the layout or the barrier it reads here.
    alive: () => untrack(() => hooks.alive()),
    frozen: () => untrack(() => isLifetimeFrozen(binding.tabLifetimeId)),
    freshClientId: newUuid,
    proveSpent: (id, upTo) => proveSpent(id, upTo),
    storeNow: () => untrack(() => storeCopyNowForTab(binding.tabId).stored),
    probeFile: () => api.probeFile(binding.path),
    changed: hooks.changed,
    get maxEditableBytes() {
      return hub.budget;
    },
  };
}

// ---- wakes and the close barrier ------------------------------------------

let watching = false;
/// When the page last went hidden, while it has not been woken since.
let hiddenAt: number | null = null;

/// Every bound pump is woken on a resume, a persisted pageshow or a return
/// online, and dials again once the barrier of a close comes down. Set up
/// with the first pump, so a page that never has one listens to nothing.
function watchOnce(): void {
  if (watching) return;
  watching = true;
  if (typeof document !== "undefined") {
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") hiddenAt ??= Date.now();
    });
  }
  installResumeWakeListeners(() => {
    // A wake with no hidden spell before it is a wall-clock jump or a
    // return online, after which a socket may be dead with no close heard.
    const gapMs = hiddenAt === null ? SILENCE_MS : Date.now() - hiddenAt;
    hiddenAt = null;
    for (const { pump } of boundPumps()) pump.wake({ gapMs, suspended: false });
  });
  onMobileTransportReplaced(() => {
    for (const { pump } of boundPumps()) pump.wake({ gapMs: 0, suspended: true });
  });
  // A frozen pump fences what it had issued and sends nothing; once the
  // barrier is down it attaches again for the server's word.
  $effect.root(() => {
    $effect(() => {
      if (closeBarrierOp() !== null) return;
      untrack(() => {
        for (const { pump } of boundPumps()) pump.kick();
      });
    });
  });
}

/// The pump of `tabId` gives up its transports and attaches again. A
/// resolution's answer arrives while its request holds the pumps at its path
/// (`resolving`), so this only fences what they had issued, and the release
/// of that hold dials once for the server's word since the answer.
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

/// Why a Save of a pumped tab wrote nothing, for the save line
/// (`formatSaveErrorLine` words it).
function heldReason(result: Exclude<SaveResult, "saved" | "unproved-concurrent-activity">, reading: PumpReading | null): string {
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

/// The save line each tab life's last held Save left, so that it ends when
/// the reading turns saved and a line another writer set stays.
const heldLines = new Map<string, string>();

/// The tab of `t`'s life the layout holds now, or null once it closed.
function liveTabOfLife(t: FileTab): FileTab | null {
  const now = liveFileTabById(t.id);
  return now !== null && now.tabLifetimeId === t.tabLifetimeId ? now : null;
}

function holdLine(t: FileTab, line: string): void {
  t.saveError = line;
  heldLines.set(t.tabLifetimeId, line);
}

function endHeldLine(t: FileTab): void {
  const line = heldLines.get(t.tabLifetimeId);
  if (line === undefined) return;
  heldLines.delete(t.tabLifetimeId);
  if (t.saveError === line) t.saveError = null;
}

/// The tab's own fields follow a reading that turned saved: its saved text
/// is its text, for every reader that still compares the two, and the line a
/// held Save left ends. Nothing is written back into the engine.
function project(tabId: string): void {
  untrack(() => {
    const live = liveFileTabById(tabId);
    if (live === null || replicaReadingOf(live)?.status !== "saved") return;
    if (live.saved !== live.content) live.saved = live.content;
    endHeldLine(live);
  });
}

configureReplicaSync({
  create(binding, hub, hooks) {
    watchOnce();
    return createPump(hostFor(binding, hub, hooks), netFor(binding), clock);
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
  // Explicit Save drains input and asks the pump for its own exchange with a
  // flush. Only a settled, error-free flush answers saved; every other result
  // keeps the save with its reason on the save line, and nothing is written
  // another way.
  async save(t: FileTab) {
    const pump = pumpOfLife(t);
    if (pump === undefined) return "classic";
    const result = await pump.save();
    const live = liveTabOfLife(t);
    if (result === "saved" || result === "unproved-concurrent-activity") {
      if (live !== null) endHeldLine(live);
      return "saved";
    }
    if (live !== null) holdLine(live, heldReason(result, untrack(() => replicaReadingOf(live))));
    return "held";
  },
  // A pump lets go only when its hub does: never at a view's leaving or a
  // session's release. A rename takes the tab off the pump's path; the pump
  // finds that at its next turn and stops, so its readers hear of it now.
  release(tabId: string, _immediate: boolean, leavingPath?: boolean) {
    if (leavingPath === true) queueMicrotask(() => pumpFor(tabId)?.kick());
  },
  // A resolution's request for `path` is out: the pumps there send nothing
  // until it is dealt with, and then attach again for the server's word.
  resolving(path: string, out: boolean) {
    for (const { binding, pump } of boundPumps()) {
      if (binding.path !== path) continue;
      if (out) pump.freeze();
      else pump.thaw();
    }
  },
  // True in every state of a pumped hub, whatever its transport: this one
  // answer keeps the classic debounce, autosave, a close's save, the release
  // rearm, sibling mirroring and Save here from writing the text whole.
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
  // The resolution's answer is the server's: the pump attaches again and the
  // engine takes what the server holds, never the answer's text over T.
  tookDisk(tabId: string) {
    reattach(tabId);
  },
  tookResolution(tabId: string) {
    if (pumpFor(tabId) === undefined) return false;
    reattach(tabId);
    return true;
  },
  bufferEnded() {},
});

// ---- the local text -------------------------------------------------------

/// Saves the text a pumped tab holds now, T, as a file: the desktop's
/// Downloads or a browser download, by the cross-shell transfer helper. The
/// server's copy can lack edits a pumped tab holds, so a download of one
/// never reads it. Resolves with why it failed, or null.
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
