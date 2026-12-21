/// The transport pump for one document replica. It dials the document
/// socket, checks every hello, hands attach answers and live frames to the
/// engine, pushes the head run one batch at a time, falls back to the sync
/// route when the socket fails or goes quiet, and runs an explicit Save as
/// one sync exchange that asks for a flush. The engine decides what a frame
/// means for the text; the pump decides when to send and when to give a
/// transport up.
///
/// Headless: the hub, the network and the clock come in through `PumpHost`,
/// `PumpNet` and `PumpClock`. One pump serves one hub load and never
/// outlives it. Every socket callback, timer and sync continuation carries
/// the generation it was issued under and does nothing once a newer attempt
/// or an invalidation has replaced it, and each first checks that the
/// host's binding still stands.
///
/// What it never does: send while the host is frozen or the replica blocks
/// publication, hold two pushes in flight across both transports, number or
/// renumber an edit itself, read an error's message, or write T whole.

import {
  applyReset,
  applyResume,
  beginAttach,
  blocksPublication,
  buildPushBatch,
  distrust,
  MAX_SEQ,
  needsReattach,
  noteDetached,
  noteError,
  noteHello,
  noteServerFrame,
  numberHeldInput,
  planOversizeRepair,
  queueOf,
  receiveUpdates,
  rekey,
  requestSnapshot,
  stopReplica,
  type PushBounds,
  type Replica,
  type Step,
  type StopReason,
  type UpdateId,
} from "./replica";
import {
  isClosedFrame,
  isConflictFrame,
  isErrorFrame,
  isFlushFrame,
  isPushFailedFrame,
  isPushReplyFrame,
  isSyncResponse,
  type AttachQuery,
  type FlushFrame,
  type PushFailedFrame,
  type PushFrame,
  type PushOkFrame,
  type PushStaleFrame,
  type SnapshotFrame,
  type UpdatesFrame,
} from "./wire";

/// Inbound quiet with work pending for this long retires the socket.
export const SILENCE_MS = 4000;
export const PUSH_RETRY_MIN_MS = 250;
export const PUSH_RETRY_MAX_MS = 4000;
export const WS_RETRY_MIN_MS = 1000;
export const WS_RETRY_MAX_MS = 16000;
export const ATTACH_RETRY_MIN_MS = 1000;
export const ATTACH_RETRY_MAX_MS = 30000;
export const SYNC_TIMEOUT_MS = 8000;
/// A socket batch fills to the target; one update alone may pass it, but
/// stays strictly below 16 MiB.
export const WS_TARGET = 8 * 1024 * 1024;
export const WS_CEILING = 16 * 1024 * 1024 - 1;
/// A whole sync request, inclusive.
export const HTTP_LIMIT = 64 * 1024 * 1024;
/// A size repair whose spent record or store did not prove tries again at
/// most this often, however often the pump is kicked.
export const PROOF_RETRY_MS = 1000;

/// A server that lacks either cap drops `seq` or answers without durable
/// receipts, so nothing may be sent to it.
const REQUIRED_CAPS = ["durable-ack", "lineage"] as const;

/// Sync statuses that refuse the request before any side effect: the same
/// body would be refused again.
const REFUSED_STATUSES: readonly number[] = [400, 413, 415, 422];
const DENIED_STATUSES: readonly number[] = [401, 403];

export type ProbeResult = "present" | "absent" | "unknown";

/// The hub side of one pumped load.
export interface PumpHost {
  /// The hub's current replica.
  replica(): Replica;
  /// Installs an engine step and publishes its revision.
  apply(step: Step<string>): void;
  /// Makes every view read its pending input now.
  drainInput(): void;
  /// Whether the tab lifetime, load generation and path are still bound and
  /// the hub is not retired.
  alive(): boolean;
  /// Whether the close barrier is raised: nothing may be sent.
  frozen(): boolean;
  freshClientId(): string;
  /// Writes and reads back the spent record for `id` through `upTo`.
  proveSpent(id: string, upTo: number): boolean;
  /// Stores a recovery copy of the current T synchronously; true once proved.
  storeNow(): boolean;
  /// A GET of the file bound to this load: only a current 404 is `absent`.
  probeFile(): Promise<ProbeResult>;
  /// The reading may have changed.
  changed(): void;
  readonly maxEditableBytes: number;
}

/// The caller's half of every attach: the workspace-relative path, the
/// window and the optional holder.
export interface SyncFields {
  path: string;
  w: string;
  h?: string;
}

/// The flat `POST /api/doc/sync` body. `epoch` and `version` equal the
/// push's own when it carries one.
export interface SyncBody {
  path: string;
  w: string;
  h?: string;
  client: string;
  epoch?: string;
  version?: number;
  base_sha256?: string;
  mtime_ns?: string;
  snapshot?: 1;
  push?: PushFrame;
  flush?: true;
}

export interface SyncReply {
  status: number;
  body: unknown;
}

export interface PumpNet {
  /// Opens `GET /api/doc/ws` with the caller's path, window and holder.
  openSocket(query: AttachQuery): PumpSocket;
  /// Answers every status without throwing; rejects only on a network
  /// failure or an abort.
  postSync(body: SyncBody, signal: AbortSignal): Promise<SyncReply>;
  syncFields(): SyncFields;
}

/// No `onopen`: opening proves nothing, and the first frame must be a hello.
export interface PumpSocket {
  send(text: string): void;
  close(code?: number): void;
  onmessage: ((text: string) => void) | null;
  onclose: ((code: number) => void) | null;
}

export interface PumpClock {
  now(): number;
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(id: unknown): void;
}

/// Why a queued update cannot go: the text it leaves is over the budget and
/// no repair applies yet, or a repair could not prove its record or store.
export type SizeBlock = "over-budget" | "unproved-spent" | "unproved-store";

export interface PumpReading {
  readonly status: "saved" | "unsaved" | "offline";
  /// The server's message from the last `push-failed`.
  readonly recordFailure: string | null;
  readonly flushError: string | null;
  readonly conflict: boolean;
  readonly stop: StopReason | null;
  readonly missing: boolean;
  readonly sizeBlocked: SizeBlock | null;
  /// The status of a refused sync request (400, 401, 403, 413, 415, 422).
  readonly exchangeRefused: number | null;
}

/// `unsettled`: the exchange answered and flushed, but local work is still
/// queued (a stale or skipped push, or an attach-only Save). `refused`: the
/// sync route refused the request before acting on it.
export type SaveResult =
  | "saved"
  | "unproved-concurrent-activity"
  | "unsettled"
  | "record-failed"
  | "flush-error"
  | "refused"
  | "unavailable"
  | "unknown"
  | "blocked"
  | "stopped"
  | "missing";

export type SettleResult = "settled" | "down" | "abort" | "deadline";

export interface Wake {
  gapMs: number;
  suspended: boolean;
}

export interface ReplicaPump {
  /// Dials at once. Kicks before it do nothing: the host starts the pump
  /// once the load's tokens are written.
  start(): void;
  /// Called on every local revision: pushes, dials or numbers held input as
  /// the state allows.
  kick(): void;
  /// Foreground, online, resume or persisted pageshow.
  wake(info: Wake): void;
  save(): Promise<SaveResult>;
  reading(): PumpReading;
  settledNow(): boolean;
  whenSettled(deadlineAt: number, signal: AbortSignal): Promise<SettleResult>;
  freeze(): void;
  thaw(): void;
  retire(): void;
}

export function createPump(host: PumpHost, net: PumpNet, clock: PumpClock): ReplicaPump {
  return new Pump(host, net, clock);
}

type Via = "ws" | "http";

/// One transport attempt: a hello first, then the attach answer, then live
/// frames.
interface Conn {
  readonly via: Via;
  readonly gen: number;
  phase: "hello" | "answer" | "live";
  /// A socket's attach query, applied to the replica at its hello.
  readonly query?: AttachQuery;
}

interface Dial {
  readonly socket: PumpSocket;
  readonly conn: Conn;
}

interface SaveRun {
  readonly promise: Promise<SaveResult>;
  resolve(result: SaveResult): void;
}

interface Exchange {
  readonly conn: Conn;
  readonly controller: AbortController;
  timer: unknown;
  readonly pushed: boolean;
  save: SaveRun | null;
  /// A reply to the embedded push, or a reset answer, which skips it.
  pushAnswered: boolean;
  pushFailed: boolean;
  /// The frame just handled when it was a flush: the last one of a complete
  /// reply is the forced final flush.
  lastFlush: FlushFrame | null;
}

/// A file probe after a refused attach; a Save waiting on the refusal
/// learns its result from the probe.
interface Probe {
  readonly gen: number;
  readonly save: SaveRun | null;
}

/// The push in flight, on the attempt that carried it.
interface Slot {
  readonly gen: number;
  readonly client: string;
  readonly upTo: number;
}

interface Waiter {
  finish(result: SettleResult): void;
}

type Next = "now" | "backoff" | "none";
/// How an exchange ended: its reply read through, cut short by a frame,
/// lost (timeout, network, 503 or a malformed body), refused by status, or
/// replaced by a newer attempt.
type Ending = "complete" | "dropped" | "unknown" | "refused" | "overtaken";
type TimerName = "ws-retry" | "attach-retry" | "push-retry" | "proof-retry" | "silence" | "sync-fresh";

function isRecord(x: unknown): x is Record<string, unknown> {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}

function hasWork(r: Replica): boolean {
  return r.heldInput !== null || queueOf(r).length > 0;
}

function targetVersion(r: Replica): number {
  return r.question !== null ? r.question.theirs.version : r.base?.version ?? -1;
}

function saveRun(): SaveRun {
  let resolve!: (result: SaveResult) => void;
  const promise = new Promise<SaveResult>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function syncBody(fields: SyncFields, query: AttachQuery, push: PushFrame | null, flush: boolean): SyncBody {
  const body: SyncBody = { path: fields.path, w: fields.w, client: query.client };
  if (fields.h !== undefined) body.h = fields.h;
  if (query.epoch !== undefined) body.epoch = query.epoch;
  if (query.version !== undefined) body.version = query.version;
  if (query.base_sha256 !== undefined) body.base_sha256 = query.base_sha256;
  if (query.mtime_ns !== undefined) body.mtime_ns = query.mtime_ns;
  if (query.snapshot === 1) body.snapshot = 1;
  if (push !== null) {
    // The server refuses a push whose base differs from the request's.
    body.epoch = push.epoch;
    body.version = push.version;
    body.push = push;
  }
  if (flush) body.flush = true;
  return body;
}

function sameReading(a: PumpReading, b: PumpReading): boolean {
  return a.status === b.status && a.recordFailure === b.recordFailure && a.flushError === b.flushError &&
    a.conflict === b.conflict && a.stop === b.stop && a.missing === b.missing && a.sizeBlocked === b.sizeBlocked &&
    a.exchangeRefused === b.exchangeRefused;
}

class Pump implements ReplicaPump {
  readonly #host: PumpHost;
  readonly #net: PumpNet;
  readonly #clock: PumpClock;

  #started = false;
  #retired = false;
  /// Stopped or missing: nothing is dialed or sent again.
  #halted = false;
  #missing = false;
  #frozen = false;
  /// A 401 or 403 from the sync route: nothing is sent until a wake.
  #denied = false;
  #generation = 0;
  #busy = false;
  #rekick = false;

  #ws: Dial | null = null;
  #http: Exchange | null = null;
  #probe: Probe | null = null;
  #slot: Slot | null = null;
  readonly #timers = new Map<TimerName, unknown>();

  #silentRedials = 0;
  #resyncs = 0;
  #wsDelay = WS_RETRY_MIN_MS;
  #attachDelay = ATTACH_RETRY_MIN_MS;
  #pushDelay = PUSH_RETRY_MIN_MS;
  #syncOkAt: number | null = null;

  #recordFailure: string | null = null;
  #flushError: string | null = null;
  #conflict = false;
  #sizeBlock: { readonly reason: SizeBlock; readonly entry: UpdateId } | null = null;
  #exchangeRefused: number | null = null;

  /// A Save not yet dispatched; later calls join it.
  #saveWaiting: SaveRun | null = null;
  readonly #waiters = new Set<Waiter>();
  #last: PumpReading;

  constructor(host: PumpHost, net: PumpNet, clock: PumpClock) {
    this.#host = host;
    this.#net = net;
    this.#clock = clock;
    this.#last = this.#read();
  }

  start(): void {
    this.#continue(null, () => {
      this.#started = true;
    });
  }

  kick(): void {
    if (this.#busy) {
      // A step the pump installs can come back as a kick; it runs once the
      // current transition ends, never in the middle of one.
      this.#rekick = true;
      return;
    }
    this.#continue(null, () => {});
  }

  wake(info: Wake): void {
    this.#continue(null, () => {
      const denied = this.#denied;
      this.#denied = false;
      // After a real gap the socket may be dead without a close event; a
      // denial ends only here.
      if (info.gapMs >= SILENCE_MS || info.suspended || denied) {
        this.#invalidate();
        this.#dial();
      }
    });
  }

  save(): Promise<SaveResult> {
    if (this.#retired) return Promise.resolve("unavailable");
    if (this.#saveWaiting !== null) return this.#saveWaiting.promise;
    const run = saveRun();
    this.#saveWaiting = run;
    // Dispatch waits for any exchange in flight; the drive at the end of
    // this transition sends it when none is.
    this.#continue(null, () => this.#host.drainInput());
    return run.promise;
  }

  reading(): PumpReading {
    return this.#retired ? this.#last : this.#read();
  }

  settledNow(): boolean {
    return !this.#retired && !this.#outstanding(this.#host.replica());
  }

  whenSettled(deadlineAt: number, signal: AbortSignal): Promise<SettleResult> {
    if (this.#retired) return Promise.resolve("down");
    if (this.settledNow()) return Promise.resolve("settled");
    if (signal.aborted) return Promise.resolve("abort");
    const now = this.#clock.now();
    if (now >= deadlineAt) return Promise.resolve("deadline");
    if (!this.#transportUp()) return Promise.resolve("down");
    return new Promise((resolve) => {
      const onAbort = (): void => waiter.finish("abort");
      const timer = this.#clock.setTimeout(() => waiter.finish("deadline"), deadlineAt - now);
      const waiter: Waiter = {
        finish: (result) => {
          if (!this.#waiters.delete(waiter)) return;
          this.#clock.clearTimeout(timer);
          signal.removeEventListener("abort", onAbort);
          resolve(result);
        },
      };
      this.#waiters.add(waiter);
      signal.addEventListener("abort", onAbort);
    });
  }

  freeze(): void {
    this.#continue(null, () => {
      this.#frozen = true;
      // Work already issued settles on the reattach after a thaw.
      this.#invalidate();
    });
  }

  thaw(): void {
    this.#continue(null, () => {
      this.#frozen = false;
    });
  }

  retire(): void {
    if (this.#retired) return;
    // The hub may already hold the next load's replica, so retiring installs
    // no step.
    this.#invalidate(false);
    this.#retired = true;
    for (const name of [...this.#timers.keys()]) this.#disarm(name);
    this.#saveWaiting?.resolve("unavailable");
    this.#saveWaiting = null;
    for (const waiter of [...this.#waiters]) waiter.finish("down");
  }

  // Transitions.

  /// Runs `fn` for a callback issued under `gen` (null for calls and
  /// timers that outlive attempts), unless the pump is retired, the host's
  /// binding is gone or a newer attempt has replaced the one it belongs to.
  #continue(gen: number | null, fn: () => void): void {
    if (this.#retired) return;
    if (!this.#host.alive()) {
      this.retire();
      return;
    }
    if (gen !== null && gen !== this.#generation) return;
    this.#enter(fn);
  }

  #enter(fn: () => void): void {
    if (this.#busy) {
      fn();
      return;
    }
    this.#busy = true;
    try {
      fn();
      this.#rekick = true;
      while (this.#rekick && !this.#retired) {
        this.#rekick = false;
        this.#drive();
      }
    } finally {
      this.#busy = false;
      this.#rekick = false;
    }
    this.#settle();
  }

  /// After every transition: number held input, push or dial as the state
  /// allows, and dispatch a waiting Save once no exchange is in flight.
  #drive(): void {
    if (!this.#started || this.#retired) return;
    const halted = this.#isHalted();
    if (!halted && !this.#isFrozen()) this.#numberHeld();
    // A Save on a stopped or frozen pump still answers, at dispatch.
    if (this.#saveWaiting !== null && this.#http === null) {
      this.#dispatchSave();
      return;
    }
    if (halted) return;
    this.#dropStaleSizeBlock();
    const ws = this.#ws;
    if (ws !== null) {
      if (ws.conn.phase === "live") this.#driveLive();
      return;
    }
    if (this.#http === null && this.#probe === null && !this.#timers.has("ws-retry") && !this.#timers.has("attach-retry")) {
      this.#dial();
    }
  }

  #driveLive(): void {
    if (this.#slot !== null) return;
    const r = this.#host.replica();
    // Frames under a cleared or settled attachment, a pending reset or a
    // distrusted run reach nothing: only a new attach moves on.
    if (r.attachedClient === null || needsReattach(r) || r.pendingReset || r.distrusted.size > 0) {
      this.#redial("now");
      return;
    }
    if (this.#timers.has("push-retry") || this.#isFrozen() || this.#denied || blocksPublication(r)) return;
    this.#pump(r);
  }

  /// At the last number the allocator moves once nothing of it is queued,
  /// and the input held behind the queue takes the fresh allocator's first
  /// number.
  #numberHeld(): void {
    let r = this.#host.replica();
    if (r.heldInput === null || queueOf(r).some((u) => u.client === r.clientId)) return;
    if (r.nextSeq >= MAX_SEQ) {
      this.#host.apply(rekey(r, this.#host.freshClientId()));
      r = this.#host.replica();
    }
    this.#host.apply(numberHeldInput(r));
  }

  #settle(): void {
    if (this.#retired) return;
    this.#syncSilence();
    const next = this.#read();
    if (!sameReading(next, this.#last)) {
      this.#last = next;
      this.#host.changed();
    }
    if (this.#retired) return;
    for (const waiter of [...this.#waiters]) {
      if (this.settledNow()) waiter.finish("settled");
      else if (!this.#transportUp()) waiter.finish("down");
    }
  }

  // Pushing.

  #pump(r: Replica): void {
    const built = buildPushBatch(r, this.#wsBounds());
    switch (built.outcome) {
      case "sent": {
        const ws = this.#ws!;
        const batch = built.batch!;
        this.#host.apply(built);
        this.#slot = { gen: ws.conn.gen, client: batch.updates[0].clientID, upTo: batch.updates[batch.updates.length - 1].seq };
        try {
          ws.socket.send(JSON.stringify(batch));
        } catch {
          this.#redial("backoff");
        }
        return;
      }
      case "too-large-frame":
        // One update too large for a socket frame may still fit a sync
        // request. A refused request is not repeated by itself.
        if (this.#exchangeRefused === null && this.#exchange("carry", null)) return;
        this.#repair(built.blocking!);
        return;
      case "too-large-text":
        this.#repair(built.blocking!);
        return;
      case "none":
        return;
    }
  }

  /// An update whose intermediate text is over the budget: replace an
  /// unsent run once its record and T are proved stored, distrust a sent
  /// one once its record is proved, or hold it and say so.
  #repair(blocking: UpdateId): void {
    const max = this.#host.maxEditableBytes;
    let plan = planOversizeRepair(this.#host.replica(), max, this.#host.freshClientId());
    if (plan.kind === "rekey") {
      this.#host.apply(rekey(this.#host.replica(), this.#host.freshClientId()));
      plan = planOversizeRepair(this.#host.replica(), max, this.#host.freshClientId());
    }
    // A proof that failed is tried again when its timer runs out, not on
    // every keystroke: each try writes storage. The block it set stands.
    if ((plan.kind === "replace" || plan.kind === "distrust") && this.#timers.has("proof-retry")) return;
    switch (plan.kind) {
      case "replace": {
        if (!this.#host.proveSpent(plan.spent.id, plan.spent.upTo)) return this.#unproved("unproved-spent", blocking);
        if (!this.#host.storeNow()) return this.#unproved("unproved-store", blocking);
        // The store may have installed a step of its own: plan again on the
        // replica as it is now, for the same numbers.
        const again = planOversizeRepair(this.#host.replica(), max, this.#host.freshClientId());
        if (again.kind !== "replace" || again.spent.id !== plan.spent.id || again.spent.upTo !== plan.spent.upTo) return;
        this.#sizeBlock = null;
        this.#host.apply(again.step);
        this.#rekick = true;
        return;
      }
      case "distrust":
        if (!this.#host.proveSpent(plan.spent.id, plan.spent.upTo)) return this.#unproved("unproved-spent", blocking);
        this.#sizeBlock = null;
        // The drive reattaches for the snapshot a distrusted run needs.
        this.#host.apply(distrust(this.#host.replica(), [plan.spent.id]));
        this.#rekick = true;
        return;
      default:
        this.#blockSize("over-budget", blocking);
    }
  }

  #blockSize(reason: SizeBlock, entry: UpdateId): void {
    this.#sizeBlock = { reason, entry };
  }

  #unproved(reason: SizeBlock, entry: UpdateId): void {
    this.#blockSize(reason, entry);
    this.#arm("proof-retry", PROOF_RETRY_MS, null, () => {});
  }

  #dropStaleSizeBlock(): void {
    const block = this.#sizeBlock;
    if (block === null) return;
    const queued = queueOf(this.#host.replica()).some((u) => u.client === block.entry.client && u.seq === block.entry.seq);
    if (!queued) this.#sizeBlock = null;
  }

  #wsBounds(): PushBounds {
    return { maxEditableBytes: this.#host.maxEditableBytes, target: WS_TARGET, ceiling: WS_CEILING, wrap: (push) => JSON.stringify(push) };
  }

  // The socket.

  /// The attach takes effect on the replica at the hello, when the server
  /// has registered the socket: one that fails before it leaves a proven
  /// attachment standing for the next exchange.
  #dial(): void {
    if (!this.#canSend()) return;
    this.#invalidate();
    const gen = ++this.#generation;
    const query = beginAttach(this.#host.replica()).query;
    const conn: Conn = { via: "ws", gen, phase: "hello", query };
    let socket: PumpSocket;
    try {
      socket = this.#net.openSocket(query);
    } catch {
      this.#invalidate();
      this.#exchange("fallback", null);
      return;
    }
    this.#ws = { socket, conn };
    socket.onmessage = (text) => this.#continue(gen, () => this.#wsMessage(conn, text));
    socket.onclose = () => this.#continue(gen, () => this.#wsClosed(conn));
  }

  #wsMessage(conn: Conn, text: string): void {
    if (this.#fenced()) return;
    let frame: unknown;
    try {
      frame = JSON.parse(text);
    } catch {
      this.#redial("backoff");
      return;
    }
    this.#frame(conn, frame);
  }

  /// A socket that closes before its hello never opened as far as the pump
  /// can tell, so the sync route takes over at once.
  #wsClosed(conn: Conn): void {
    if (this.#fenced()) return;
    const failedOpen = conn.phase === "hello";
    this.#invalidate();
    if (failedOpen) this.#exchange("fallback", null);
    else this.#scheduleWs();
  }

  /// Inbound quiet while work is pending: retire the socket and dial again,
  /// and after two quiet sockets in a row try the sync route instead. Only
  /// a socket can be quiet; an exchange has its own timeout, and a retry in
  /// backoff dials when it is due.
  #silent(): void {
    if (this.#ws === null || !this.#canSend()) return;
    this.#silentRedials += 1;
    this.#invalidate();
    if (this.#silentRedials >= 2) this.#exchange("fallback", null);
    else this.#dial();
  }

  /// A continuation that arrives while the host is frozen fences its
  /// attempt; a thaw or the next kick reattaches.
  #fenced(): boolean {
    if (!this.#isFrozen()) return false;
    this.#invalidate();
    return true;
  }

  // Frames, from either transport.

  #frame(conn: Conn, frame: unknown): void {
    // Only a frame that passes its guards proves the attempt is alive.
    if (this.#handle(conn, frame)) this.#disarm("silence");
  }

  #handle(conn: Conn, f: unknown): boolean {
    if (conn.phase === "hello") return this.#hello(conn, f);
    if (!isRecord(f) || typeof f.type !== "string") return this.#invalid(conn);
    switch (f.type) {
      case "moved":
        this.#stopAs("moved");
        return true;
      case "removed":
        this.#enterMissing();
        return true;
      case "error":
        return this.#error(conn, f);
    }
    return conn.phase === "answer" ? this.#answer(conn, f) : this.#live(conn, f);
  }

  /// Each attempt proves both caps on its own hello: a capability is never
  /// carried over from an earlier connection.
  #hello(conn: Conn, f: unknown): boolean {
    if (!isRecord(f) || f.type !== "hello") return this.#invalid(conn);
    const caps = Array.isArray(f.caps) ? f.caps.filter((c): c is string => typeof c === "string") : null;
    if (caps === null || !REQUIRED_CAPS.every((cap) => caps.includes(cap))) {
      this.#stopAs("older-server");
      return true;
    }
    if (conn.query !== undefined) {
      const attach = beginAttach(this.#host.replica());
      // The server registered the identity the socket opened with; one the
      // replica no longer names would answer for neither.
      if (JSON.stringify(attach.query) !== JSON.stringify(conn.query)) {
        this.#drop(conn, "now");
        return true;
      }
      this.#host.apply(attach);
    }
    this.#host.apply(noteHello(this.#host.replica(), caps));
    conn.phase = "answer";
    return true;
  }

  #answer(conn: Conn, f: Record<string, unknown>): boolean {
    const r = this.#host.replica();
    let step: Step<string>;
    if (f.type === "updates") step = applyResume(r, f as unknown as UpdatesFrame);
    else if (f.type === "snapshot") step = applyReset(r, f as unknown as SnapshotFrame);
    else return this.#invalid(conn);
    this.#host.apply(step);
    switch (step.outcome) {
      case "resync":
        return this.#resync(conn);
      case "mismatch":
        this.#drop(conn, "now");
        return true;
      case "stopped":
        this.#halt();
        return true;
      case "ignored":
        return this.#invalid(conn);
    }
    this.#answered(conn, f);
    return true;
  }

  #answered(conn: Conn, f: Record<string, unknown>): void {
    conn.phase = "live";
    this.#resyncs = 0;
    this.#attachDelay = ATTACH_RETRY_MIN_MS;
    if (conn.via === "ws") {
      this.#silentRedials = 0;
      this.#wsDelay = WS_RETRY_MIN_MS;
    }
    if (f.type === "snapshot") {
      if (typeof f.conflicted === "boolean") this.#conflict = f.conflicted;
      // A reset skips the push a sync request carried.
      if (this.#slot?.gen === conn.gen) this.#slot = null;
      this.#markPushAnswered(conn, false);
    }
    const r = this.#host.replica();
    if (!hasWork(r) && r.question === null) this.#recordFailure = null;
  }

  #live(conn: Conn, f: Record<string, unknown>): boolean {
    switch (f.type) {
      case "updates": {
        const step = receiveUpdates(this.#host.replica(), f as unknown as UpdatesFrame);
        this.#host.apply(step);
        if (step.outcome === "resync") return this.#resync(conn);
        if (step.outcome === "mismatch") this.#drop(conn, "now");
        else if (step.outcome === "stopped") this.#halt();
        return true;
      }
      case "push-ok":
      case "push-stale":
        return isPushReplyFrame(f) ? this.#pushAnswer(conn, f) : this.#invalid(conn);
      case "push-failed":
        return isPushFailedFrame(f) ? this.#pushAnswer(conn, f) : this.#invalid(conn);
      case "flush":
        if (!isFlushFrame(f)) return this.#invalid(conn);
        if (f.error !== undefined) this.#flushError = f.error;
        else if (!f.dirty) this.#flushError = null;
        if (this.#http?.conn === conn) this.#http.lastFlush = f;
        return true;
      case "conflict":
        if (!isConflictFrame(f)) return this.#invalid(conn);
        this.#conflict = f.active;
        return true;
      case "closed":
        if (!isClosedFrame(f)) return this.#invalid(conn);
        this.#drop(conn, "backoff");
        return true;
      case "hello":
      case "snapshot":
        return this.#invalid(conn);
      default:
        // Presence frames and any a later server adds carry nothing here.
        return true;
    }
  }

  #pushAnswer(conn: Conn, f: PushOkFrame | PushStaleFrame | PushFailedFrame): boolean {
    const slot = this.#slot;
    if (slot === null || slot.gen !== conn.gen) return this.#invalid(conn);
    const step = noteServerFrame(this.#host.replica(), f);
    this.#host.apply(step);
    if (step.outcome === "resync") return this.#resync(conn);
    const r = this.#host.replica();
    if (f.type === "push-ok") {
      // The echo comes first and settles the batch; an ok without it, or
      // at a head this replica has not reached, means frames went missing.
      const echoPending = queueOf(r).some((u) => u.client === slot.client && u.seq <= slot.upTo);
      if (echoPending || targetVersion(r) < f.version) return this.#invalid(conn);
      this.#slot = null;
      this.#markPushAnswered(conn, false);
      this.#pushDelay = PUSH_RETRY_MIN_MS;
      this.#recordFailure = null;
      return true;
    }
    this.#slot = null;
    if (f.type === "push-stale") {
      this.#markPushAnswered(conn, false);
      // Short of the head the stale reply names, only a reattach catches up.
      if (targetVersion(r) < f.version) this.#drop(conn, "backoff");
      return true;
    }
    this.#markPushAnswered(conn, true);
    this.#recordFailure = f.message;
    // The queue, its sent bound and the socket stay; the retry waits on one
    // timer that no kick can cut short. An exchange ends here anyway, and
    // the socket that follows it is paced by its own backoff.
    if (conn.via === "ws") this.#arm("push-retry", this.#pushDelay, conn.gen, () => {});
    this.#pushDelay = Math.min(this.#pushDelay * 2, PUSH_RETRY_MAX_MS);
    return true;
  }

  #markPushAnswered(conn: Conn, failed: boolean): void {
    const ex = this.#http;
    if (ex === null || ex.conn !== conn) return;
    ex.pushAnswered = true;
    if (failed) ex.pushFailed = true;
  }

  #error(conn: Conn, f: Record<string, unknown>): boolean {
    if (!isErrorFrame(f)) return this.#invalid(conn);
    // The reason alone decides; the message is for people.
    const reason = f.reason;
    switch (reason) {
      case "version-overflow":
        this.#stopAs("version-overflow");
        return true;
      case "attach-failed":
        this.#attachFailed();
        return true;
      case "not-recorded":
        // The push task failed after the frame was read: whether its prefix
        // landed is settled by echo or receipt on a reattach under the same
        // client, not by a resend.
        this.#host.apply(noteError(this.#host.replica(), reason));
        this.#drop(conn, "now");
        return true;
    }
    this.#host.apply(noteError(this.#host.replica(), reason));
    if (reason === "malformed-frame" || reason === "bad-changeset") this.#host.apply(requestSnapshot(this.#host.replica()));
    this.#drop(conn, "backoff");
    return true;
  }

  /// A refused attach proves nothing about the file: only the file route's
  /// own 404, for this load, proves it is gone.
  #attachFailed(): void {
    this.#host.apply(noteError(this.#host.replica(), "attach-failed"));
    const ex = this.#http;
    const save = ex?.save ?? null;
    if (ex !== null) ex.save = null;
    this.#invalidate();
    const gen = this.#generation;
    this.#probe = { gen, save };
    let probe: Promise<ProbeResult>;
    try {
      probe = this.#host.probeFile();
    } catch {
      probe = Promise.resolve("unknown");
    }
    probe.then(
      (found) => this.#continue(gen, () => this.#probed(found)),
      () => this.#continue(gen, () => this.#probed("unknown")),
    );
  }

  #probed(found: ProbeResult): void {
    const save = this.#probe?.save ?? null;
    this.#probe = null;
    if (found === "absent") {
      this.#enterMissing();
      save?.resolve("missing");
      return;
    }
    save?.resolve("unknown");
    if (!this.#canSend()) return;
    this.#arm("attach-retry", this.#attachDelay, this.#generation, () => this.#dial());
    this.#attachDelay = Math.min(this.#attachDelay * 2, ATTACH_RETRY_MAX_MS);
  }

  #resync(conn: Conn): boolean {
    // Answers that keep naming a position this replica cannot follow call
    // for a snapshot rather than another attempt at the same position.
    this.#resyncs += 1;
    if (this.#resyncs >= 2) this.#host.apply(requestSnapshot(this.#host.replica()));
    this.#drop(conn, "backoff");
    return false;
  }

  #invalid(conn: Conn): boolean {
    this.#drop(conn, "backoff");
    return false;
  }

  /// Ends `conn`'s attempt and goes on as `next` says.
  #drop(conn: Conn, next: Next): void {
    const ex = this.#http;
    if (ex !== null && ex.conn === conn) {
      this.#endExchange(ex, "dropped", next);
      return;
    }
    this.#redial(next);
  }

  #redial(next: Next): void {
    this.#invalidate();
    if (next === "now") this.#dial();
    else if (next === "backoff") this.#scheduleWs();
  }

  #scheduleWs(): void {
    if (!this.#canSend()) return;
    this.#arm("ws-retry", this.#wsDelay, this.#generation, () => this.#dial());
    this.#wsDelay = Math.min(this.#wsDelay * 2, WS_RETRY_MAX_MS);
  }

  // The sync route.

  /// One finite attach over `POST /api/doc/sync`. It carries a push only
  /// from a proven attachment at head (a live socket's, or the one a
  /// complete exchange left), and selects and marks the prefix before
  /// `beginAttach` clears that attachment. A carry that cannot fit answers
  /// false and changes nothing.
  #exchange(kind: "fallback" | "carry" | "save", save: SaveRun | null): boolean {
    if (!this.#canSend()) {
      save?.resolve(this.#haltVerdict() ?? "unavailable");
      return false;
    }
    const fields = this.#net.syncFields();
    const flush = kind === "save";
    let push: PushFrame | null = null;
    if (this.#provenAtHead()) {
      const r = this.#host.replica();
      const preview = beginAttach(r).query;
      const built = buildPushBatch(r, {
        maxEditableBytes: this.#host.maxEditableBytes,
        target: HTTP_LIMIT,
        ceiling: HTTP_LIMIT,
        wrap: (p) => JSON.stringify(syncBody(fields, preview, p, flush)),
      });
      if (built.outcome === "sent") {
        this.#host.apply(built);
        push = built.batch;
      }
    }
    if (kind === "carry" && push === null) return false;
    this.#invalidate();
    const gen = ++this.#generation;
    const attach = beginAttach(this.#host.replica());
    this.#host.apply(attach);
    const body = syncBody(fields, attach.query, push, flush);
    const controller = new AbortController();
    const ex: Exchange = {
      conn: { via: "http", gen, phase: "hello" },
      controller,
      timer: null,
      pushed: push !== null,
      save,
      pushAnswered: false,
      pushFailed: false,
      lastFlush: null,
    };
    ex.timer = this.#clock.setTimeout(() => this.#continue(gen, () => this.#endExchange(ex, "unknown", "backoff")), SYNC_TIMEOUT_MS);
    this.#http = ex;
    if (push !== null) {
      this.#slot = { gen, client: push.updates[0].clientID, upTo: push.updates[push.updates.length - 1].seq };
    }
    let reply: Promise<SyncReply>;
    try {
      reply = this.#net.postSync(body, controller.signal);
    } catch (e) {
      reply = Promise.reject(e);
    }
    reply.then(
      (res) => this.#continue(gen, () => this.#replied(ex, res)),
      () => this.#continue(gen, () => this.#endExchange(ex, "unknown", "backoff")),
    );
    return true;
  }

  /// The engine's attachment is the proof: a live socket's answer, or a
  /// complete exchange's (see `#endExchange`), made it, with both caps on
  /// its own hello; every doubtful ending and every registration of another
  /// attempt clears it, and `buildPushBatch` carries nothing without it. A
  /// push in flight leaves its outcome open, so the exchange attaches only
  /// and settles it by echo or receipt.
  #provenAtHead(): boolean {
    return this.#slot === null;
  }

  #replied(ex: Exchange, res: SyncReply): void {
    if (this.#fenced()) return;
    const { status, body } = res;
    if (status === 200 && isSyncResponse(body)) {
      this.#syncOkAt = this.#clock.now();
      this.#exchangeRefused = null;
      this.#arm("sync-fresh", SILENCE_MS, null, () => {});
      for (const frame of body.frames) {
        if (this.#http !== ex) return;
        ex.lastFlush = null;
        this.#frame(ex.conn, frame);
      }
      this.#endExchange(ex, "complete", "backoff");
      return;
    }
    if (status === 404) {
      this.#stopAs("older-server");
      return;
    }
    if (REFUSED_STATUSES.includes(status)) {
      this.#exchangeRefused = status;
      this.#endExchange(ex, "refused", "backoff");
      return;
    }
    if (DENIED_STATUSES.includes(status)) {
      this.#exchangeRefused = status;
      this.#denied = true;
      this.#endExchange(ex, "refused", "none");
      return;
    }
    this.#endExchange(ex, "unknown", "backoff");
  }

  /// An exchange is a finite attachment. A complete reply whose answer
  /// attached at head, with any push it carried answered or skipped by a
  /// reset, leaves that attachment proven, so the next exchange can carry
  /// the prefix even when no socket ever opens. Anything less detaches: a
  /// push it left unanswered is settled by the next attach.
  #endExchange(ex: Exchange, ending: Ending, next: Next): void {
    if (this.#http !== ex) return;
    this.#http = null;
    this.#generation += 1;
    this.#clock.clearTimeout(ex.timer);
    ex.controller.abort();
    if (this.#slot?.gen === ex.conn.gen) this.#slot = null;
    const proven = ending === "complete" && ex.conn.phase === "live" && !(ex.pushed && !ex.pushAnswered);
    if (!proven) this.#host.apply(noteDetached(this.#host.replica()));
    if (ex.save !== null) ex.save.resolve(this.#verdict(ex, ending));
    if (this.#isHalted() || this.#saveWaiting !== null) return;
    // After a Save the socket comes back at once; otherwise in backoff.
    const then = ex.save !== null && next !== "none" ? "now" : next;
    if (then === "now") this.#dial();
    else if (then === "backoff") this.#scheduleWs();
  }

  // Save.

  #dispatchSave(): void {
    const run = this.#saveWaiting!;
    this.#saveWaiting = null;
    if (!this.#canSend()) {
      run.resolve(this.#haltVerdict() ?? "unavailable");
      return;
    }
    this.#host.drainInput();
    this.#exchange("save", run);
  }

  /// A Save's result comes from its own exchange alone: settled local work
  /// and a final flush that is clean, or dirty with no error, which only
  /// says something newer may be on its way to disk.
  #verdict(ex: Exchange, ending: Ending): SaveResult {
    const halted = this.#haltVerdict();
    if (halted !== null) return halted;
    if (ending === "refused") return "refused";
    if (ex.pushFailed) return "record-failed";
    const final = ex.lastFlush;
    if (final?.error !== undefined) return "flush-error";
    // A reply that ends without its attach answer, or with its push neither
    // answered nor skipped by a reset, is incomplete.
    if (ending !== "complete" || final === null || ex.conn.phase !== "live" || (ex.pushed && !ex.pushAnswered)) {
      return "unknown";
    }
    const r = this.#host.replica();
    if (blocksPublication(r) || this.#sizeBlock !== null) return "blocked";
    if (hasWork(r)) return "unsettled";
    return final.dirty ? "unproved-concurrent-activity" : "saved";
  }

  #haltVerdict(): "stopped" | "missing" | null {
    if (this.#missing) return "missing";
    return this.#isHalted() ? "stopped" : null;
  }

  // Stops.

  #stopAs(why: StopReason): void {
    this.#host.apply(stopReplica(this.#host.replica(), why));
    this.#halt();
  }

  #enterMissing(): void {
    this.#missing = true;
    this.#halt();
  }

  /// Terminal for this load: both transports and every timer end, nothing
  /// is dialed or pushed again, and T is stored at once.
  #halt(): void {
    this.#halted = true;
    this.#invalidate();
    for (const name of [...this.#timers.keys()]) this.#disarm(name);
    this.#saveWaiting?.resolve(this.#haltVerdict() ?? "stopped");
    this.#saveWaiting = null;
    this.#host.storeNow();
  }

  /// Ends the current attempt, whichever transport it is on: a later
  /// callback of it finds a newer generation. A push in flight stays marked
  /// sent in the engine, and the next attach settles it. Only an attempt
  /// the server registered detaches the replica: a socket that never got
  /// its hello changed nothing, and a proven attachment outlives it.
  #invalidate(detach = true): void {
    this.#generation += 1;
    this.#disarm("ws-retry");
    this.#disarm("attach-retry");
    this.#disarm("push-retry");
    const probe = this.#probe;
    this.#probe = null;
    probe?.save?.resolve(this.#haltVerdict() ?? "unknown");
    this.#slot = null;
    let registered = false;
    const ws = this.#ws;
    if (ws !== null) {
      this.#ws = null;
      registered = ws.conn.phase !== "hello";
      try {
        ws.socket.close();
      } catch {
        // Already closed.
      }
    }
    const ex = this.#http;
    if (ex !== null) {
      this.#http = null;
      registered = true;
      this.#clock.clearTimeout(ex.timer);
      ex.controller.abort();
      ex.save?.resolve(this.#verdict(ex, "overtaken"));
    }
    if (detach && registered) this.#host.apply(noteDetached(this.#host.replica()));
  }

  // Timers.

  #arm(name: TimerName, ms: number, gen: number | null, fn: () => void): void {
    this.#disarm(name);
    const id = this.#clock.setTimeout(() => {
      if (this.#timers.get(name) !== id) return;
      this.#timers.delete(name);
      this.#continue(gen, fn);
    }, ms);
    this.#timers.set(name, id);
  }

  #disarm(name: TimerName): void {
    if (!this.#timers.has(name)) return;
    this.#clock.clearTimeout(this.#timers.get(name));
    this.#timers.delete(name);
  }

  /// One clock from the first pending work, including before any socket
  /// opens. Only inbound frames restart it (by disarming it, so this arms a
  /// fresh one); typing, sending and opening never do. Work the pump holds
  /// back itself, behind a push backoff or a size block, waits on nothing
  /// from the server, so it counts only while a push is in flight: a quiet
  /// server there is no reason to give up a socket that answered.
  #syncSilence(): void {
    const r = this.#host.replica();
    const heldBack = this.#sizeBlock !== null || this.#timers.has("push-retry");
    const pending = this.#slot !== null || this.#saveOpen() || (hasWork(r) && !heldBack);
    if (!pending || !this.#started || this.#isHalted() || this.#isFrozen()) {
      this.#disarm("silence");
      return;
    }
    if (!this.#timers.has("silence")) this.#arm("silence", SILENCE_MS, null, () => this.#silent());
  }

  // State.

  #canSend(): boolean {
    return this.#started && !this.#retired && !this.#isHalted() && !this.#denied && !this.#isFrozen();
  }

  #isHalted(): boolean {
    return this.#halted || this.#host.replica().stopped !== null;
  }

  #isFrozen(): boolean {
    return this.#frozen || this.#host.frozen();
  }

  #saveOpen(): boolean {
    return this.#saveWaiting !== null || this.#http?.save != null || this.#probe?.save != null;
  }

  /// A live socket or an exchange in flight; a socket still dialing is not.
  #transportUp(): boolean {
    return this.#ws?.conn.phase === "live" || this.#http !== null;
  }

  #outstanding(r: Replica): boolean {
    return hasWork(r) || r.question !== null || r.pendingReset || r.poisoned || r.distrusted.size > 0 ||
      r.stopped !== null || this.#halted || this.#missing || this.#saveOpen();
  }

  #read(): PumpReading {
    const r = this.#host.replica();
    const failure = this.#recordFailure !== null || this.#flushError !== null || this.#conflict || this.#sizeBlock !== null;
    const syncFresh = this.#syncOkAt !== null && this.#clock.now() - this.#syncOkAt < SILENCE_MS;
    const usable = this.#ws?.conn.phase === "live" || syncFresh;
    const status = !this.#outstanding(r) && !failure ? "saved" : usable ? "unsaved" : "offline";
    return {
      status,
      recordFailure: this.#recordFailure,
      flushError: this.#flushError,
      conflict: this.#conflict,
      stop: r.stopped,
      missing: this.#missing,
      sizeBlocked: this.#sizeBlock?.reason ?? null,
      exchangeRefused: this.#exchangeRefused,
    };
  }
}
