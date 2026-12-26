/// The pumps of pumped hubs: what each one runs on (the hub, the document socket and sync route, the close barrier and the resolutions out, recovery copies and spent records, a real clock) and what the tab module asks of them as a live session kind: saves, close and reload hooks.
///
/// A pump exists only for a load that installed a hub (`installTabDoc` in the hub registry): one whose text was eligible, in a page that had not opted out of live sync as the load started. Every member below answers for such a tab alone and defers on every other, so in a page of classic tabs nothing here runs: no pump, no socket, no listener and no timer.
///
/// A pump is its tab's one writer: no member hands a save to the classic path, and none writes the tab's text whole. What a pump decides reaches the tab's own fields only as its save line, for that line's older readers, never back into the engine; the file's time and size a snapshot or a flush names go to the tree's entry. What an explicit Save answered is the tab's own state beside the pump's reading (`replicaSaveOutcome`).

import type { ChangeDesc, Extension, StateEffect } from "@codemirror/state";
import { ViewPlugin, type EditorView, type ViewUpdate } from "@codemirror/view";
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
import {
  clearPeersEffect,
  cursorFrameEffects,
  mapPeerRange,
  peersIn,
  remoteCursorsField,
  removePeerEffect,
  rosterRestampEffects,
} from "../editor/collab/remoteCursors";
import { isLifetimeFrozen, onCloseBarrierMoved } from "./closeBarrier.svelte";
import { basename } from "./format";
import { freshAllocator, numberingAllowed, ownsName, proveSpentHeld, storeCopyNowForTab, storeOfferCopy, wantName } from "./recoveryCopies.svelte";
import type { Mirror } from "./replica/mirror";
import {
  createPump,
  SILENCE_MS,
  type PumpClock,
  type PumpHost,
  type PumpNet,
  type PumpReading,
  type PumpSocket,
  type Presence,
  type ReplicaPump,
  type SaveResult,
} from "./replica/pump";
import type { StopReason } from "./replica/replica";
import type { AttachQuery, PeerCursor } from "./replica/wire";
import {
  boundPumps,
  configureReplicaSync,
  hubFor,
  publishPumpAddress,
  pumpFor,
  replicaReadingOf,
  type PumpBinding,
} from "./tabDocs.svelte";
import {
  followTabToPath,
  formatSaveErrorLine,
  heldByOwnMove,
  liveFileTabById,
  noteSavedStat,
  registerLiveSessionKind,
  renamesFollowed,
  SAVE_HERE_MOVING_REASON,
  tabSendsNothing,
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

/// Every pump's network: each dial names the path the pump read from its address as the dial went out.
const net: PumpNet = {
  openSocket: (query, path) => pumpSocket(createSocket(attachUrl(path, query))),
  postSync: (body, signal) => api.docSync(body, signal),
  syncFields: (path) => ({ path, w: sessionWindowId(), h: clientHolder() }),
};

/// The load a pump serves: its binding, whose address holds the renames its tab had followed when the pump was bound, and the registry's word on whether the binding stands (the pump is still its tab's hub's, under the same load, and the tab is of the same life at its address's path).
interface Served {
  readonly binding: PumpBinding;
  readonly bound: () => boolean;
}

const served = new WeakMap<ReplicaPump, Served>();

/// Whether `pump` still serves the load it was made for: its binding stands and the tab has followed no rename its address does not hold. A tab renamed away and back stands at its path again, but its pump may have retired while it was away, and its file is the one the second rename moved there.
function stillServes(pump: ReplicaPump): boolean {
  const s = served.get(pump);
  return s !== undefined && untrack(() => s.bound() && renamesFollowed(s.binding.tabId) === s.binding.address().renames);
}

/// The host of the pump made for `binding`. `kick` reaches that pump once it exists: a name it waited for was granted.
function hostFor(binding: PumpBinding, hub: Mirror, hooks: { alive(): boolean; changed(): void }, kick: () => void): PumpHost {
  const lifetime = binding.tabLifetimeId;
  // The text a load reserved to verify a saved file must find there, until the first attach answer settles the check.
  let expected = binding.verify ?? null;
  return {
    replica: () => hub.replica(),
    address: () => binding.address(),
    apply: (step) => hub.applyStep(step),
    drainInput: () => hub.drainInput(),
    // The pump's turns run from sockets, timers and calls; none of them follows the layout or the barrier it reads here.
    alive: () => untrack(() => hooks.alive()),
    // Between a pump's making and its first hold (`followHolds`) this alone keeps it from sending, and so it does at a path a follow dials before its hold there is taken.
    frozen: (target) => held(binding, target),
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
    // Of the load's own tab alone: the copy is that tab's text, and its id is no lifetime's, so every page offers it and no load claims it.
    keepOfferCopy: () =>
      untrack(() => {
        const tab = liveFileTabById(binding.tabId);
        return tab !== null && tab.tabLifetimeId === lifetime && storeOfferCopy(tab) !== null;
      }),
    // The files route's 404 proves only that no file is at the path now. It says the load's file is gone only while the tab is still that load's, at the path of the address the probe went out under, with no rename followed past that address's count (the file may have gone and come back by two), and while no move of this page's that captured the tab as it stands is taking the path away (`heldByOwnMove`), whose own rename leaves nothing there. Any other answer is no proof either way.
    probeFile: async (signal: AbortSignal) => {
      const at = binding.address();
      const found = await api.probeFile(at.path, signal);
      if (found !== "absent") return found;
      const holds = untrack(() => hooks.alive() && renamesFollowed(binding.tabId) === at.renames && !heldByOwnMove(binding.tabId));
      return holds ? "absent" : "unknown";
    },
    // Only a move that captured the tab as it stands puts its check off: one opened or reloaded after the send is checked at once.
    leaving: () => untrack(() => heldByOwnMove(binding.tabId)),
    // The one guarded rekey of a follow: the tab moves with the address in this turn, or nothing does.
    moveTo: (from, to) =>
      untrack(() => {
        const at = binding.address();
        if (!hooks.alive() || at.path !== from.path || at.renames !== from.renames) return "lost";
        if (held(binding, to)) return "held";
        if (!followTabToPath(binding.tabId, lifetime, from.path, to)) return "lost";
        publishPumpAddress(binding, { path: to, renames: from.renames + 1 });
        return "moved";
      }),
    // A follow that moved on to another path takes up the holds there.
    changed: () => {
      hooks.changed();
      followHolds();
    },
    presence: (p) => presenceOf(hub, binding.tabId).hear(p),
    // The file the server wrote or read is the one at the load's address, whatever tab shows it: the tree's entry takes its time and size.
    diskStat: (mtimeNs, size) => noteSavedStat(binding.address().path, mtimeNs, size),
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

/// Whether something holds the pump of `binding`: the barrier of a close over its tab's life, or a resolution out at its address's path or at `target`, the path its follow dials (null outside a follow), where the file the follow commits to may be answered for.
function held(binding: PumpBinding, target: string | null): boolean {
  if (untrack(() => isLifetimeFrozen(binding.tabLifetimeId)) || resolutionsOut.has(binding.address().path)) return true;
  return target !== null && resolutionsOut.has(target);
}

/// Every bound pump follows its holds. The first hold freezes it in the call that took it, so nothing it had issued (a socket, an exchange, a probe, a timer) can apply anything after the close captured the tab or the resolution went out. When the last hold ends it thaws, attaching again under a new generation for the server's word, a follow's at its current phase; a pump whose binding no longer stands (a close that removed the tab, a rename that took it off the path) retires instead, since nothing it holds is to be sent from there, and the registry reads it stopped.
function followHolds(): void {
  for (const { binding, pump } of boundPumps()) {
    const hold = held(binding, pump.following()?.target ?? null);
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

/// Every bound pump is woken on a return from hidden, a thaw from a freeze, a persisted pageshow or a return online, and follows its holds at every raise and lower of a close's barrier. Set up with the first pump, so a page that never has one listens to nothing.
function watchOnce(): void {
  if (watching) return;
  watching = true;
  if (typeof document !== "undefined") {
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") hiddenAt ??= Date.now();
    });
  }
  installResumeWakeListeners((reason) => {
    // A wake with no hidden spell before it is a wall-clock jump or a return online, after which a socket may be dead with no close heard.
    const gapMs = hiddenAt === null ? SILENCE_MS : Date.now() - hiddenAt;
    hiddenAt = null;
    // A frozen page heard nothing, and the browser may end its sockets as it thaws (Chrome closes them then), so a thaw attaches every pump again at once, past the socket's backoff, however short the freeze. The dial still waits for the page's names, which the freeze put in doubt until the wake check settles it.
    const wake = reason === "resume" ? { gapMs: 0, suspended: true } : { gapMs, suspended: false };
    for (const { pump } of boundPumps()) pump.wake(wake);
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

// ---- presence -------------------------------------------------------------

/// The most often a pumped tab's own caret goes out: a trailing-edge throttle on its moves, which reads the caret when it fires. The fade of a peer's name flag (`remoteCursors.ts`) assumes about this rate.
const CURSOR_THROTTLE_MS = 100;

/// A caret the live socket relayed that moved, or one that went, since the views last took any. One that moved is in T's offsets, as `HubPresence` keeps every caret.
type PresenceStep = { readonly moved: PeerCursor } | { readonly gone: number };

/// A try again after a busy hub: a frame, then a zero timeout, so CodeMirror has read what its own frame reads.
interface Retry {
  frame: number | null;
  timer: ReturnType<typeof setTimeout> | null;
}

/// One hub's presence: the other attachments' carets its pump's live socket relays, the editor views over the hub that show them, and this page's own caret going out. It lives as long as the hub, so a view that mounts again shows at once what is known.
///
/// A transaction into a view that composes, or holds input CodeMirror has not read, throws that input away (`cmInput.ts`), so carets reach the views only while the hub says none is busy. Until then they wait, and each view is rebuilt from what is known once the hub is idle.
///
/// Every caret kept here is in T's offsets: the hub tells of each change of T, with a view mounted or none, and each caret moves through it (`#textChanged`). So a view that takes a caret later shows it where the text moved it, and what the socket says next of a caret replaces what was kept.
class HubPresence {
  readonly extension: Extension;
  readonly #views = new Set<EditorView>();
  /// The view whose selection is the tab's caret: the latest to mount or to take the focus.
  #owner: EditorView | null = null;
  /// Every caret the live socket relays, by attach id: where it last said, moved through each change of T since.
  readonly #peers = new Map<number, PeerCursor>();
  /// Views to rebuild from `#peers`, with no name flag shown: one that mounted, every view after a seed or a clear, and every view a busy hub kept from taking what came.
  readonly #stale = new Set<EditorView>();
  /// What moved or went since the views last took anything, for the views not rebuilt.
  #steps: PresenceStep[] = [];
  /// Views whose name flags follow a roster change.
  readonly #restamp = new Set<EditorView>();
  #queued = false;
  #retry: Retry | null = null;
  #send: ReturnType<typeof setTimeout> | null = null;

  constructor(
    readonly tabId: string,
    readonly hub: Mirror,
  ) {
    hub.onTextChange((change) => this.#textChanged(change));
    // A plugin may not dispatch while its view is built or updated: what it asks for runs at the end of the turn.
    this.extension = [
      remoteCursorsField,
      ViewPlugin.define((view) => {
        this.#join(view);
        return {
          update: (u: ViewUpdate) => this.#viewUpdated(view, u),
          destroy: () => this.#leave(view),
        };
      }),
    ];
  }

  hear(p: Presence): void {
    switch (p.kind) {
      case "seed":
      case "clear":
        this.#peers.clear();
        if (p.kind === "seed") for (const c of p.cursors) this.#peers.set(c.id, c);
        for (const view of this.#views) this.#stale.add(view);
        this.#steps = [];
        break;
      case "moved":
        this.#peers.set(p.cursor.id, p.cursor);
        this.#steps.push({ moved: p.cursor });
        break;
      case "gone":
        this.#peers.delete(p.id);
        this.#steps.push({ gone: p.id });
        break;
    }
    this.#schedule();
  }

  /// T changed: every caret kept moves through the change, one still waiting for the views in `#steps` with the rest, since the views take both as T's offsets. Nothing is dispatched: a view that shows a caret moves it through the same change in its own field, and one that does not takes it from here later.
  #textChanged(change: ChangeDesc): void {
    for (const [id, c] of this.#peers) this.#peers.set(id, mapCaret(c, change));
    this.#steps = this.#steps.map((step) => ("moved" in step ? { moved: mapCaret(step.moved, change) } : step));
  }

  restamp(): void {
    for (const view of this.#views) this.#restamp.add(view);
    this.#schedule();
  }

  #join(view: EditorView): void {
    this.#views.add(view);
    this.#owner = view;
    shownPresences.add(this);
    if (this.#peers.size === 0) return;
    this.#stale.add(view);
    this.#schedule();
  }

  #leave(view: EditorView): void {
    this.#views.delete(view);
    this.#stale.delete(view);
    this.#restamp.delete(view);
    if (this.#owner === view) this.#owner = [...this.#views].pop() ?? null;
    if (this.#views.size > 0) return;
    shownPresences.delete(this);
    if (this.#send !== null) clearTimeout(this.#send);
    this.#send = null;
    this.#endRetry();
  }

  #viewUpdated(view: EditorView, u: ViewUpdate): void {
    const focused = u.focusChanged && view.hasFocus;
    if (focused) this.#owner = view;
    if (this.#owner === view && (u.selectionSet || focused)) this.#moved();
  }

  /// The owner's caret moved: it goes out when the throttle fires, as it is then. A hub whose pump has let go sends nothing, so nothing is timed.
  #moved(): void {
    if (this.#send !== null || pumpFor(this.tabId) === undefined) return;
    this.#send = setTimeout(() => {
      this.#send = null;
      this.#sendCaret();
    }, CURSOR_THROTTLE_MS);
  }

  #sendCaret(): void {
    untrack(() => {
      const view = this.#owner;
      const pump = pumpFor(this.tabId);
      const tab = liveFileTabById(this.tabId);
      if (view === null || pump === undefined || tab === null || hubFor(this.tabId) !== this.hub || tabSendsNothing(tab)) return;
      // The owner's selection is in T's offsets only while no view lags or holds input: the throttle runs again until then.
      if (this.hub.busy()) {
        this.#moved();
        return;
      }
      const sel = view.state.selection.main;
      pump.sendCursor(sel.anchor, sel.head);
    });
  }

  #schedule(): void {
    if (this.#queued) return;
    this.#queued = true;
    queueMicrotask(() => {
      this.#queued = false;
      this.#flush();
    });
  }

  #flush(): void {
    this.#count();
    if (this.hub.busy()) {
      for (const view of this.#views) this.#stale.add(view);
      this.#steps = [];
      this.#restamp.clear();
      this.#armRetry();
      return;
    }
    const steps = this.#steps;
    this.#steps = [];
    for (const view of this.#views) {
      const effects: StateEffect<unknown>[] = this.#stale.has(view)
        ? this.#seeds(view)
        : [...(this.#restamp.has(view) ? rosterRestampEffects(view.state) : []), ...steps.flatMap(stepEffects)];
      if (effects.length > 0) view.dispatch({ effects });
    }
    this.#stale.clear();
    this.#restamp.clear();
  }

  /// The view's carets replaced by every one known, as stale seeds that show no name flag.
  #seeds(view: EditorView): StateEffect<unknown>[] {
    if (this.#peers.size === 0 && peersIn(view.state).size === 0) return [];
    return [clearPeersEffect.of(null), ...[...this.#peers.values()].flatMap((c) => cursorFrameEffects(c, { fresh: false }))];
  }

  /// Other windows with a caret here: a window's other attachments and this window's own are not peers.
  #count(): void {
    const self = sessionWindowId();
    const windows = new Set<string>();
    for (const c of this.#peers.values()) if (c.w !== self) windows.add(c.w);
    if (windows.size === 0) peerCounts.delete(this.hub);
    else if (peerCounts.get(this.hub) !== windows.size) peerCounts.set(this.hub, windows.size);
  }

  #armRetry(): void {
    if (this.#retry !== null) return;
    const retry: Retry = { frame: null, timer: null };
    this.#retry = retry;
    retry.frame = requestAnimationFrame(() => {
      retry.frame = null;
      retry.timer = setTimeout(() => {
        this.#retry = null;
        this.#flush();
      }, 0);
    });
  }

  #endRetry(): void {
    const retry = this.#retry;
    this.#retry = null;
    if (retry === null) return;
    if (retry.frame !== null) cancelAnimationFrame(retry.frame);
    if (retry.timer !== null) clearTimeout(retry.timer);
  }
}

/// `c` through a change of T, by the rule an editor's field moves a caret it shows (`mapPeerRange`). A frame may name offsets past T's end, which a view clamps as it paints them: they are clamped here first, since a change maps no offset past the text it was made over.
function mapCaret(c: PeerCursor, change: ChangeDesc): PeerCursor {
  return { ...c, ...mapPeerRange(Math.min(c.anchor, change.length), Math.min(c.head, change.length), change) };
}

function stepEffects(step: PresenceStep): StateEffect<unknown>[] {
  return "moved" in step ? cursorFrameEffects(step.moved) : [removePeerEffect.of({ id: step.gone })];
}

const presences = new WeakMap<Mirror, HubPresence>();
/// The presences some view shows, which a roster change reaches.
const shownPresences = new Set<HubPresence>();
/// Per hub, how many other windows have a caret in its live document, while any does.
const peerCounts = new SvelteMap<Mirror, number>();

function presenceOf(hub: Mirror, tabId: string): HubPresence {
  let p = presences.get(hub);
  if (p === undefined) {
    p = new HubPresence(tabId, hub);
    presences.set(hub, p);
  }
  return p;
}

/// The extension that shows the carets of a pumped tab's peers in an editor view over `hub`, and sends the tab's own: one value for the hub's life, as the hub's own is, so a host that keeps its extensions stable reconfigures nothing.
export function replicaPresence(tabId: string, hub: Mirror): Extension {
  return presenceOf(hub, tabId).extension;
}

/// How many other windows have a caret in the live document of `tab`'s hub, as its pump's socket relays them. Reactive.
export function replicaPeers(tab: FileTab): number {
  const hub = hubFor(tab.id);
  return hub === undefined ? 0 : peerCounts.get(hub) ?? 0;
}

/// A `session_roster` snapshot applied: the carets every view over a pumped hub shows take their peers' names from it, with no name flag shown anew.
export function replicaRosterChanged(): void {
  for (const p of shownPresences) p.restamp();
}

// ---- the save line --------------------------------------------------------

const STOP_WORDS: Record<StopReason, string> = {
  "older-server": "the server cannot keep live edits for this file",
  crlf: "the file has Windows line endings",
  moved: "the file moved",
  "version-overflow": "the server cannot record more edits for this file",
};

/// A stop whose move could not be verified: nothing proves where the file went, so the text is only the tab's.
const UNVERIFIED_STOP = "live editing stopped: the move could not be verified";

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
      return reading?.unverified === true ? UNVERIFIED_STOP : `live editing stopped: ${STOP_WORDS[reading?.stop ?? "moved"]}`;
    case "missing":
      return "the file is gone";
    case "moving":
      return SAVE_HERE_MOVING_REASON;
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
  /// T when the Save answered: any change of it ends the outcome, unless the outcome is `cut`.
  readonly text: string;
  /// The Save's exchange was cut short by the follow of a moved file or a check of whether it is gone, and its answer is unknown: whether it wrote is never learned. It stands across typing, the move and Saves held meanwhile, until a Save that went out after answers.
  readonly cut: boolean;
  /// The reason the tab's own save line holds for its older readers, or null.
  readonly held: string | null;
  readonly shown: ReplicaSaveOutcome;
}

/// The last explicit Save's outcome, by tab life, until something supersedes it: the next Save's start, a change of T, the pump giving up the load, for work the reading tracks the reading turning saved, and for a Save held while the load's place was unresolved the follow's or the check's end. An outcome a follow or a check cut short (`cut`) stands until a Save that went out after answers.
const outcomes = new SvelteMap<string, Outcome>();

/// Drops the outcomes of tab lives the layout no longer holds, with the pump and the text each one keeps.
function forgetClosedOutcomes(): void {
  for (const [lifetime, o] of outcomes) {
    if (liveFileTabById(o.tabId)?.tabLifetimeId !== lifetime) outcomes.delete(lifetime);
  }
}

function outcomeStands(tab: FileTab, o: Outcome, reading: PumpReading | null): boolean {
  if (reading === null || (ENDS_WHEN_SAVED.has(o.shown.result) && reading.status === "saved")) return false;
  if (o.shown.result === "moving" && !placeUnresolved(o.pump, reading)) return false;
  return stillServes(o.pump) && (o.cut || untrack(() => hubFor(tab.id)?.text()) === o.text);
}

/// Whether `pump` is finding out where its load's file is, or whether it is: a follow or an absence check is unresolved.
function placeUnresolved(pump: ReplicaPump, reading: PumpReading): boolean {
  return reading.checking === true || untrack(() => pump.following()) !== null;
}

/// The outcome of `tab`'s last explicit Save, from the moment it answers, whatever the reading says, until it is superseded; null where none stands or no pump holds the tab. Reactive: it follows the tab's pump, its text and its reading.
export function replicaSaveOutcome(tab: FileTab): ReplicaSaveOutcome | null {
  const reading = replicaReadingOf(tab);
  const o = outcomes.get(tab.tabLifetimeId);
  return o !== undefined && outcomeStands(tab, o, reading) ? o.shown : null;
}

/// Records what a Save answered as `t`'s outcome; `sent` says whether the Save's own exchange went out.
function recordOutcome(t: FileTab, pump: ReplicaPump, result: SaveResult, sent: boolean): void {
  const reading = untrack(() => replicaReadingOf(t));
  // A Save that sent nothing, held while the place is found out or answered before any exchange could go, leaves a cut-short Save's unknown standing: only the answer of a Save that went out replaces it.
  if (!sent && outcomes.get(t.tabLifetimeId)?.cut === true) return;
  endOutcome(t);
  forgetClosedOutcomes();
  const held = isHeld(result) ? heldReason(result, reading) : null;
  const line = held !== null ? formatSaveErrorLine(held) : result === "unproved-concurrent-activity" ? UNPROVED_SAVE_LINE : null;
  const cut = result === "unknown" && reading !== null && placeUnresolved(pump, reading);
  outcomes.set(t.tabLifetimeId, { tabId: t.id, pump, text: untrack(() => hubFor(t.id)?.text() ?? ""), cut, held, shown: { result, line } });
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

/// The tab's save line follows its pump's reading, outside every view's update: a Save's outcome that no longer stands ends with its line. Nothing else of the tab is written from the reading, its saved text included, and nothing is written back into the engine.
function project(tabId: string): void {
  untrack(() => {
    forgetClosedOutcomes();
    const live = liveFileTabById(tabId);
    if (live === null) return;
    const reading = replicaReadingOf(live);
    const o = outcomes.get(live.tabLifetimeId);
    if (o !== undefined && !outcomeStands(live, o, reading)) endOutcome(live);
  });
}

configureReplicaSync({
  create(binding, hub, hooks) {
    watchOnce();
    // A grant can land inside the turn that asked for the name, so the kick it brings runs after that turn.
    let made: ReplicaPump | null = null;
    // The pump starts in the disk conflict its binding names, so its first reading already holds what the load's read said; a cold binding's pump starts holding the lookup of its file.
    const pump = createPump(hostFor(binding, hub, hooks, () => queueMicrotask(() => made?.kick())), net, clock, binding.conflictDisk, binding.cold === true);
    made = pump;
    served.set(pump, { binding, bound: hooks.alive });
    // The registry binds the pump once this returns. One made while a hold is on is frozen as soon as it is bound; until then its host's `frozen` holds it.
    if (held(binding, null)) queueMicrotask(followHolds);
    return pump;
  },
  storeNow: (tabId) => untrack(() => storeCopyNowForTab(tabId).stored),
  renames: (tabId) => untrack(() => renamesFollowed(tabId)),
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
  // Its start ends what the Save before it answered, except an unknown a follow or a check cut short, which only a Save that goes out and answers replaces. Its answer is the tab's only while the tab still has the life, the load and the pump that ran it: a retired pump's answer, or one for a load since replaced, says nothing of the tab now and is dropped. A dirty final flush with no error answers "unproved": a save, whose outcome says it is not proved on disk, and which a caller that reads the file takes as not saved.
  //
  // `beforeSave` runs in this turn, just before the pump takes the Save, so an edit it makes is in the exchange the Save sends.
  async save(t: FileTab, beforeSave?: () => void) {
    const pump = pumpOfLife(t);
    if (pump === undefined) return "classic";
    const before = liveTabOfLife(t) ?? t;
    // A cut-short Save's unknown is ended by the answer of a Save that went out, never by one held at once or one that could not go.
    if (outcomes.get(before.tabLifetimeId)?.cut !== true) endOutcome(before);
    beforeSave?.();
    const note = { sent: false };
    const result = await pump.save(note);
    const live = liveTabOfLife(t);
    if (live === null || !stillServes(pump)) return "held";
    recordOutcome(live, pump, result, note.sent);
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
    for (const { binding, pump } of boundPumps()) if (binding.address().path === path) pump.heardConflictDisk(disk);
  },
  // Nothing classic asks these of a pumped tab: each classic write, and each question of what a tab holds unsaved, reads the tab's pump first, by its binding and its reading, and stops there.
  savePaused: () => false,
  unflushed: () => false,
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
