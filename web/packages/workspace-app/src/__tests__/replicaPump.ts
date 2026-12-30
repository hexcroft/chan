// Doubles for the replica pump's tests: a clock that moves only when told, a socket and a sync route that record what the pump sends and deliver what a test answers, and a host over a real engine replica. Frame builders spell what a server sends.

import { expect } from "vitest";
import { ChangeSet, type ChangeSpec } from "@codemirror/state";
import {
  applyLocalTransaction,
  loadReplica,
  queueOf,
  replicaDoc,
  type Replica,
  type Step,
  type StopReason,
} from "../state/replica/replica";
import {
  createPump,
  type ProbeResult,
  type PumpAddress,
  type PumpClock,
  type PumpHost,
  type PumpNet,
  type PumpSocket,
  type ReplicaPump,
  type SaveResult,
  type SyncBody,
  type SyncFields,
  type SyncReply,
} from "../state/replica/pump";
import type { AttachQuery, PushFrame, UpdateJson } from "../state/replica/wire";

export const L1 = "1".repeat(32);
export const L2 = "2".repeat(32);
export const CAPS = ["durable-ack", "lineage"];

export class FakeClock implements PumpClock {
  #now = 0;
  #next = 1;
  readonly #timers = new Map<number, { at: number; fn: () => void }>();

  now(): number {
    return this.#now;
  }

  setTimeout(fn: () => void, ms: number): unknown {
    const id = this.#next++;
    this.#timers.set(id, { at: this.#now + Math.max(0, ms), fn });
    return id;
  }

  clearTimeout(id: unknown): void {
    this.#timers.delete(id as number);
  }

  /// Runs every timer due within `ms`, in due order, each at its own time.
  advance(ms: number): void {
    const end = this.#now + ms;
    for (;;) {
      let due: { id: number; at: number; fn: () => void } | null = null;
      for (const [id, t] of this.#timers) {
        if (t.at <= end && (due === null || t.at < due.at)) due = { id, ...t };
      }
      if (due === null) break;
      this.#timers.delete(due.id);
      this.#now = due.at;
      due.fn();
    }
    this.#now = end;
  }

  pending(): number {
    return this.#timers.size;
  }
}

export class FakeSocket implements PumpSocket {
  readonly sent: unknown[] = [];
  closed = false;
  onmessage: ((text: string) => void) | null = null;
  onclose: ((code: number) => void) | null = null;

  constructor(readonly query: AttachQuery) {}

  send(text: string): void {
    if (this.closed) throw new Error("send on a closed socket");
    this.sent.push(JSON.parse(text));
  }

  close(): void {
    this.closed = true;
  }

  deliver(...frames: unknown[]): void {
    for (const f of frames) this.onmessage?.(JSON.stringify(f));
  }

  drop(code = 1006): void {
    this.closed = true;
    this.onclose?.(code);
  }

  pushes(): PushFrame[] {
    return this.sent.filter((f): f is PushFrame => (f as { type?: unknown }).type === "push");
  }

  lastPush(): PushFrame {
    const all = this.pushes();
    if (all.length === 0) throw new Error("no push sent");
    return all[all.length - 1];
  }
}

export interface SyncCall {
  readonly body: SyncBody;
  readonly signal: AbortSignal;
  resolve(reply: SyncReply): void;
  reject(error: unknown): void;
}

/// One attach the pump sent: its transport and the path it named. The path is undefined only where a test's own wrapper dialed without one.
export interface Dialed {
  readonly via: "ws" | "sync";
  readonly path: string | undefined;
}

export class FakeNet implements PumpNet {
  readonly sockets: FakeSocket[] = [];
  readonly syncs: SyncCall[] = [];
  /// Every socket opened and every sync request posted, in order, with the path the pump named for it.
  readonly dials: Dialed[] = [];
  /// What `syncFields` answers, whatever path it is asked for: the path the pump named is in `dials`.
  fields: SyncFields = { path: "n.md", w: "w1" };
  /// The path of the last `syncFields`, which the pump asks for in the turn that posts the request.
  #fieldsPath: string | undefined = undefined;

  openSocket(query: AttachQuery, path?: string): PumpSocket {
    const s = new FakeSocket({ ...query });
    this.sockets.push(s);
    this.dials.push({ via: "ws", path });
    return s;
  }

  postSync(body: SyncBody, signal: AbortSignal): Promise<SyncReply> {
    this.dials.push({ via: "sync", path: this.#fieldsPath });
    return new Promise((resolve, reject) => {
      this.syncs.push({ body: structuredClone(body), signal, resolve, reject });
    });
  }

  syncFields(path?: string): SyncFields {
    this.#fieldsPath = path;
    return this.fields;
  }

  get socket(): FakeSocket {
    const s = this.sockets[this.sockets.length - 1];
    if (s === undefined) throw new Error("no socket opened");
    return s;
  }

  get sync(): SyncCall {
    const c = this.syncs[this.syncs.length - 1];
    if (c === undefined) throw new Error("no sync posted");
    return c;
  }
}

export class FakeHost implements PumpHost {
  r: Replica;
  bound = true;
  barrier = false;
  storeOk = true;
  /// Whether storage takes a spent record written under a name the page holds.
  spentOk = true;
  /// Whether a fresh allocator id can be had; asked for or not, `ids` counts each request.
  freshOk = true;
  /// The ids whose names the page holds; null holds every id.
  ownsIds: Set<string> | null = null;
  /// Whether held input may take numbers.
  numbering = true;
  /// The text the file must hold, until the pump says the check is settled.
  verifyText: string | null = null;
  verifiedCalls = 0;
  stores = 0;
  changes = 0;
  drains = 0;
  ids = 0;
  maxEditableBytes = 2097152;
  /// The address `address()` answers: where the load's file is.
  at: PumpAddress = { path: "n.md", renames: 0 };
  /// What `moveTo` answers where the load still stands at the address it names: "moved" moves the address.
  moveAnswer: "moved" | "held" | "lost" = "moved";
  /// Each commit the pump asked for, in order: the address it named and the path it moves to.
  readonly moves: { from: PumpAddress; to: string }[] = [];
  /// Each proof the pump asked for, in order, proved or not.
  readonly spent: { id: string; upTo: number }[] = [];
  /// The spent records storage holds, by id: the highest number each covers. A test plants one as another page left it.
  readonly records = new Map<string, number>();
  /// Each name the pump asked for, in order.
  readonly wanted: string[] = [];
  /// Each disk state the pump reported, in order: the file's time and, where the frame named one, its size.
  readonly stats: { mtimeNs: string | null; size: number | undefined }[] = [];
  /// Each file probe the pump started, with the signal it handed over.
  readonly probes: { signal: AbortSignal; resolve(found: ProbeResult): void; reject(error: unknown): void }[] = [];
  /// Whether a move the page asked for is taking the address away.
  leavingOwnMove = false;
  /// Runs on each drain, as a view handing over the input it held.
  onDrain: (() => void) | null = null;
  /// Runs after each step installed, as the app's hub tells its pump of every step by a kick at the end of the turn.
  onApply: (() => void) | null = null;

  constructor(r: Replica) {
    this.r = r;
  }

  replica(): Replica {
    return this.r;
  }

  address(): PumpAddress {
    return this.at;
  }

  apply(step: Step<string>): void {
    this.r = step.replica;
    this.onApply?.();
  }

  drainInput(): void {
    this.drains += 1;
    this.onDrain?.();
  }

  alive(): boolean {
    return this.bound;
  }

  frozen(): boolean {
    return this.barrier;
  }

  freshClientId(): string | null {
    this.ids += 1;
    return this.freshOk ? `f${this.ids}` : null;
  }

  owns(id: string): boolean {
    return this.ownsIds === null || this.ownsIds.has(id);
  }

  want(id: string): void {
    this.wanted.push(id);
  }

  numberingAllowed(): boolean {
    return this.numbering;
  }

  verify(): string | null {
    return this.verifyText;
  }

  verified(): void {
    this.verifiedCalls += 1;
    this.verifyText = null;
  }

  /// As the registry proves one: under a name the page holds the record is written, unless storage refuses it; under any other only a record already stored that covers `upTo` counts.
  proveSpent(id: string, upTo: number): boolean {
    this.spent.push({ id, upTo });
    const stored = this.records.get(id) ?? 0;
    if (!this.owns(id)) return stored >= upTo;
    if (!this.spentOk) return false;
    this.records.set(id, Math.max(stored, upTo));
    return true;
  }

  storeNow(): boolean {
    this.stores += 1;
    return this.storeOk;
  }

  probeFile(signal: AbortSignal): Promise<ProbeResult> {
    return new Promise((resolve, reject) => this.probes.push({ signal, resolve, reject }));
  }

  leaving(): boolean {
    return this.leavingOwnMove;
  }

  /// As the registry's guarded rekey: the address moves to `to` with one more rename, only where it still is the one the follow started from.
  moveTo(from: PumpAddress, to: string): "moved" | "held" | "lost" {
    this.moves.push({ from, to });
    if (!this.bound || from.path !== this.at.path || from.renames !== this.at.renames) return "lost";
    if (this.moveAnswer === "moved") this.at = { path: to, renames: from.renames + 1 };
    return this.moveAnswer;
  }

  changed(): void {
    this.changes += 1;
  }

  diskStat(mtimeNs: string | null, size: number | undefined): void {
    this.stats.push({ mtimeNs, size });
  }
}

export interface Rig {
  readonly host: FakeHost;
  readonly net: FakeNet;
  readonly clock: FakeClock;
  readonly pump: ReplicaPump;
}

export function load(content: string, id = "c1"): Replica {
  return loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
  }, id);
}

/// A pump over `r` that has not started.
export function rig(r: Replica = load("a")): Rig {
  const host = new FakeHost(r);
  const net = new FakeNet();
  const clock = new FakeClock();
  return { host, net, clock, pump: createPump(host, net, clock) };
}

/// A local edit as the mirror makes one: the engine numbers it, then the pump hears of the revision.
export function edit(t: Rig, spec: ChangeSpec): void {
  t.host.apply(applyLocalTransaction(t.host.r, ChangeSet.of(spec, replicaDoc(t.host.r).length)));
  t.pump.kick();
}

/// Types `text` at the end of T.
export function type(t: Rig, text: string): void {
  edit(t, { from: replicaDoc(t.host.r).length, insert: text });
}

export function text(t: Rig): string {
  return replicaDoc(t.host.r).toString();
}

export function seqs(t: Rig): number[] {
  return queueOf(t.host.r).map((u) => u.seq);
}

export function hello(caps: unknown = CAPS): unknown {
  return { type: "hello", caps };
}

export function resume(version = 1, epoch = L1, updates: UpdateJson[] = []): unknown {
  return { type: "updates", version, epoch, updates };
}

export function snapshot(doc: string, version: number, reset: string, landed: number | "unknown",
  extra: Record<string, unknown> = {}, epoch = L1): unknown {
  return {
    type: "snapshot", path: "n.md", doc, version, epoch, dirty: false, conflicted: false, mtime_ns: null,
    cursors: [], reset, landed, ...extra,
  };
}

/// What the server logs for a committed push: its updates at its base.
export function echo(p: PushFrame): unknown {
  return { type: "updates", version: p.version, epoch: p.epoch, updates: p.updates };
}

/// A peer's entry over a text of `len` characters, as a resume carries it.
export function peerEntry(len: number, spec: ChangeSpec): UpdateJson {
  return { clientID: "p", changes: ChangeSet.of(spec, len).toJSON() };
}

/// A peer's update over a text of `len` characters.
export function peer(len: number, spec: ChangeSpec, version: number, epoch = L1): unknown {
  return { type: "updates", version, epoch, updates: [{ clientID: "p", changes: ChangeSet.of(spec, len).toJSON() }] };
}

export function pushOk(version: number, epoch = L1): unknown {
  return { type: "push-ok", version, epoch };
}

export function pushStale(version: number, epoch = L1): unknown {
  return { type: "push-stale", version, epoch };
}

export function pushFailed(version: number, message = "no space left", epoch = L1): unknown {
  return { type: "push-failed", version, epoch, message };
}

export function flushFrame(dirty: boolean, error?: string): unknown {
  return error === undefined ? { type: "flush", dirty } : { type: "flush", dirty, error };
}

export function errorFrame(reason: string, message = "refused"): unknown {
  return { type: "error", reason, message };
}

/// The disk state the server follows every resume with, before anything else of the exchange: the conflict state and a flush frame.
export function diskState(dirty = false): unknown[] {
  return [{ type: "conflict", active: false }, flushFrame(dirty)];
}

/// Starts a Save while the view hands over `typed` as its pending input at the Save's first drain, so the Save, not an automatic push, carries it.
export function saveTyping(t: Rig, typed: string): Promise<SaveResult> {
  let drained = false;
  t.host.onDrain = () => {
    if (drained) return;
    drained = true;
    type(t, typed);
  };
  return t.pump.save();
}

/// Answers the socket's attach with a hello and an empty resume at the replica's position: the socket is live.
export function answer(t: Rig, s: FakeSocket = t.net.socket): FakeSocket {
  const r = t.host.r;
  const at = r.question !== null ? r.question.theirs : r.base!;
  s.deliver(hello(), resume(at.version, at.epoch));
  return s;
}

/// Starts the pump and makes its first socket live.
export function live(t: Rig): FakeSocket {
  t.pump.start();
  return answer(t);
}

/// Commits the socket's last push as the server does: the echo, then `push-ok` at the new head.
export function land(s: FakeSocket): PushFrame {
  const p = s.lastPush();
  s.deliver(echo(p), pushOk(p.version + p.updates.length, p.epoch));
  return p;
}

export function reply(call: SyncCall, frames: unknown[], status = 200): void {
  call.resolve({ status, body: { frames } });
}

/// Lets the sync route's promise continuations run.
export async function settle(): Promise<void> {
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
}

/// Pushes sent over every socket the pump opened.
export function sentPushes(t: Rig): number {
  return t.net.sockets.reduce((n, s) => n + s.pushes().length, 0);
}

/// A stop holds through every later edit, timer and wake: nothing is dialed, posted or pushed again, both transports are shut, and T stays.
export function holdsStop(t: Rig, why: StopReason, expected: string): void {
  expect(t.host.r.stopped).toBe(why);
  expect(text(t)).toBe(expected);
  expect(t.host.stores).toBe(1);
  expect(t.pump.reading()).toMatchObject({ stop: why });
  expect(t.pump.reading().status).not.toBe("saved");
  expect(t.net.sockets.every((s) => s.closed)).toBe(true);
  expect(t.net.syncs.every((c) => c.signal.aborted)).toBe(true);
  const counts = [t.net.sockets.length, t.net.syncs.length, sentPushes(t)];
  type(t, "!");
  t.clock.advance(120_000);
  t.pump.wake({ gapMs: 120_000, suspended: true });
  t.pump.kick();
  expect([t.net.sockets.length, t.net.syncs.length, sentPushes(t)]).toEqual(counts);
  expect(text(t)).toBe(`${expected}!`);
  expect(t.host.stores).toBe(1);
}
