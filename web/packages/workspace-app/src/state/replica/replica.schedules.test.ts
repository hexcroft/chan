// The page half of the shared document-session schedules. Each schedule is a
// transcript between pages, raw peers and one chan-server, written by hand
// from the document wire and the replica's rules. The fixture is a shared
// input: chan-server's document-session tests will also run the server half
// of the same transcripts. The first suite checks the fixture is well formed
// on its own: every change set applies to the text it is meant for, every
// placeholder is first named by the server, every attach hash names a text
// the server held, and every attach is answered by hello first. The second
// drives each schedule's page steps through the replica module.

import { readFileSync } from "node:fs";
import { describe, expect, test, vi } from "vitest";
import { ChangeSet, Text } from "@codemirror/state";
import {
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  buildPushBatch,
  isReplicaEligible,
  loadReplica,
  needsReattach,
  noteDetached,
  noteError,
  noteHello,
  noteServerFrame,
  noteSyncRoute404,
  queueOf,
  receiveUpdates,
  replicaText,
  resolveQuestion,
  restoreFromRecovery,
  serializeForRecovery,
  type Replica,
  type ReplicaLoad,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import type { PushOkFrame, PushStaleFrame, ReplicaCopy, SnapshotFrame, UpdatesFrame } from "./wire";

// Node's hash, typed here: the package declares no types for Node's modules.
const { createHash } = await vi.importActual<{
  createHash(algorithm: string): { update(text: string, encoding: string): { digest(encoding: string): string } };
}>("node:crypto");

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
type Obj = { [key: string]: Json };
interface Schedule {
  name: string;
  covers: string[];
  files: Record<string, string>;
  ignore: string[];
  steps: Obj[];
}

// Contract: fixtures/doc-schedules/schedules.json, shared transcripts chan-server's document-session tests will also run.
const FIXTURE = "../../../fixtures/doc-schedules/schedules.json";
const fixture = JSON.parse(readFileSync(FIXTURE, "utf8")) as { format: string; schedules: Schedule[] };

const DEFAULT_IGNORE = ["cursor", "cursor-gone", "flush", "conflict"];
/// The snapshot fields the fixture leaves out, as a clean session with no other attachment sends them.
const SNAPSHOT_ENVELOPE: Obj = { path: "doc.md", dirty: false, conflicted: false, mtime_ns: null, cursors: [] };
const PLACEHOLDER = /^@[LT][0-9]+$/;
const ROUTED = ["hello", "updates", "snapshot", "error", "push-ok", "push-stale"];

type Kind =
  | "load" | "edit" | "attach" | "send" | "server" | "fault" | "detach" | "save" | "restore" | "choose" | "sync404"
  | "peer" | "event" | "expect-page" | "expect-server";

const KEYS: Record<Kind, { required: string[]; optional: string[] }> = {
  load: { required: ["page", "client", "load"], optional: [] },
  edit: { required: ["page", "edit"], optional: [] },
  attach: { required: ["page", "attach"], optional: ["raw"] },
  send: { required: ["page", "send"], optional: ["drop"] },
  server: { required: ["server", "frame"], optional: ["drop", "absent", "corrupt"] },
  fault: { required: ["fault", "frame"], optional: [] },
  detach: { required: ["page", "detach"], optional: [] },
  save: { required: ["page", "save"], optional: [] },
  restore: { required: ["page", "restore", "client"], optional: [] },
  choose: { required: ["page", "choose"], optional: ["notChosen"] },
  sync404: { required: ["page", "sync404"], optional: [] },
  peer: { required: ["peer", "path", "send"], optional: [] },
  event: { required: ["event"], optional: ["path", "text", "slot", "client"] },
  "expect-page": { required: ["expect"], optional: [] },
  "expect-server": { required: ["expect"], optional: [] },
};

const EVENTS: Record<string, string[]> = {
  restart: [],
  crash: [],
  reap: ["path"],
  "disk-write": ["path", "text"],
  "store-save": ["slot"],
  rewind: ["slot"],
  "drop-lineage": ["path"],
  "evict-receipt": ["client"],
};

const PAGE_EXPECT = [
  "page", "text", "synced", "base", "queue", "nextSeq", "held", "attachedClient", "pendingReset", "poisoned",
  "question", "stopped", "needsReattach", "outcome", "viewChange", "push",
];
const HELD_FIELDS = ["minted", "sentUpTo", "landedUpTo", "landedEpoch", "inherited"];

function kindOf(step: Obj): Kind {
  if ("load" in step) return "load";
  if ("peer" in step) return "peer";
  if ("server" in step) return "server";
  if ("fault" in step) return "fault";
  if ("event" in step) return "event";
  if ("expect" in step) return isObj(step.expect) && "server" in step.expect ? "expect-server" : "expect-page";
  for (const k of ["edit", "attach", "send", "detach", "save", "restore", "choose", "sync404"] as const) {
    if (k in step) return k;
  }
  throw new Error(`no step kind in ${JSON.stringify(step)}`);
}

function isObj(x: unknown): x is Obj {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}

function where(s: Schedule, i: number): string {
  return `${s.name} step ${i}: ${JSON.stringify(s.steps[i]).slice(0, 240)}`;
}

function text(t: string): Text {
  return Text.of(t.split("\n"));
}

/// The text `changes` makes of `from`, failing when the change set was
/// written for a text of another length.
function applyChanges(from: string, changes: Json, at: string): string {
  const cs = ChangeSet.fromJSON(changes);
  expect(cs.length, `${at}: the change set is for a text of another length than ${JSON.stringify(from)}`).toBe(from.length);
  return cs.apply(text(from)).toString();
}

function sha256(t: string): string {
  return createHash("sha256").update(t, "utf8").digest("hex");
}

function updatesOf(frame: Obj): Obj[] {
  return (frame.updates as Json[]).map((u) => u as Obj);
}

/// Every placeholder string in a value.
function placeholders(x: Json, out: string[] = []): string[] {
  if (typeof x === "string" && PLACEHOLDER.test(x)) out.push(x);
  else if (Array.isArray(x)) for (const v of x) placeholders(v, out);
  else if (isObj(x)) for (const v of Object.values(x)) placeholders(v, out);
  return out;
}

/// A copy of `frame` with each dot path of `corrupt` replaced.
function corrupted(frame: Obj, corrupt: Json | undefined): Obj {
  const out = structuredClone(frame);
  if (corrupt === undefined) return out;
  for (const [path, value] of Object.entries(corrupt as Obj)) {
    const keys = path.split(".");
    let at: Json = out;
    for (const k of keys.slice(0, -1)) at = Array.isArray(at) ? at[Number(k)]! : (at as Obj)[k]!;
    const last = keys[keys.length - 1]!;
    expect(at, `corrupt path ${path} reaches a value`).toBeTypeOf("object");
    if (Array.isArray(at)) at[Number(last)] = value;
    else (at as Obj)[last] = value;
  }
  return out;
}

// -------------------------------------------------------------- shape

function checkShape(s: Schedule): void {
  expect(s.name).toMatch(/^[a-z0-9-]+$/);
  expect(Array.isArray(s.covers) && s.covers.length > 0 && s.covers.every((c) => typeof c === "string"), `${s.name}: covers`).toBe(true);
  expect(isObj(s.files) && Object.values(s.files).every((t) => typeof t === "string"), `${s.name}: files`).toBe(true);
  expect(s.ignore, `${s.name}: ignore`).toEqual(DEFAULT_IGNORE);
  expect(Object.keys(s).sort()).toEqual(["covers", "files", "ignore", "name", "steps"]);
  s.steps.forEach((step, i) => checkStep(step, s, where(s, i)));
}

function checkStep(step: Obj, s: Schedule, at: string): void {
  const kind = kindOf(step);
  const { required, optional } = KEYS[kind];
  for (const k of required) expect(k in step, `${at}: ${kind} needs ${k}`).toBe(true);
  for (const k of Object.keys(step)) expect([...required, ...optional], `${at}: ${kind} has no key ${k}`).toContain(k);
  switch (kind) {
    case "load": {
      const l = step.load as Obj;
      expect(Object.keys(l).every((k) => ["path", "content", "mtime_ns", "authority_version", "authority_epoch", "max_editable_bytes"].includes(k)), at).toBe(true);
      expect(Object.keys(s.files), `${at}: load reads a path the schedule names`).toContain(l.path);
      expect(typeof l.content, at).toBe("string");
      expect("authority_version" in l, `${at}: authority_version is always present`).toBe(true);
      if (l.authority_version === null) expect("authority_epoch" in l, `${at}: no epoch without a version`).toBe(false);
      else expect(typeof l.authority_epoch, `${at}: a version names its epoch`).toBe("string");
      for (const k of ["mtime_ns", "authority_epoch"]) {
        if (k in l) expect(l[k], `${at}: ${k} is present only with a value`).toMatch(PLACEHOLDER);
      }
      expect(l.max_editable_bytes, at).toBe(2097152);
      return;
    }
    case "attach": {
      const query = step.attach as Obj;
      expect(Object.keys(query).every((k) => ["client", "epoch", "version", "base_sha256", "snapshot", "mtime_ns"].includes(k)), at).toBe(true);
      expect(query.client, at).toMatch(/^[A-Za-z0-9_-]{1,64}$/);
      if ("snapshot" in query) expect(query.snapshot, at).toBe(1);
      const named = "epoch" in query && "version" in query;
      expect(named || !("epoch" in query || "version" in query), `${at}: epoch and version go together`).toBe(true);
      if (step.raw === true) {
        expect(named, `${at}: a raw attach names a version`).toBe(true);
        // The server takes hex in either case, so an uppercase hash is not malformed.
        expect(typeof query.base_sha256 === "string" && /^[0-9a-f]{64}$/i.test(query.base_sha256), `${at}: a raw attach's hash is missing or malformed`).toBe(false);
      } else {
        expect(step.raw, at).toBeUndefined();
        if (named) expect(query.base_sha256, `${at}: a named version carries its hash`).toMatch(/^[0-9a-f]{64}$/);
        else expect("base_sha256" in query, at).toBe(false);
        if (named) expect("mtime_ns" in query, `${at}: mtime_ns only without an epoch`).toBe(false);
      }
      return;
    }
    case "send":
    case "peer": {
      if (kind === "send" && "drop" in step) expect(step.drop, at).toBe("before-server");
      if (kind === "peer") expect(Object.keys(s.files), at).toContain(step.path);
      const f = step.send as Obj;
      expect(Object.keys(f).sort(), at).toEqual(["epoch", "type", "updates", "version"]);
      expect(f.type, at).toBe("push");
      const updates = updatesOf(f);
      expect(updates.length, at).toBeGreaterThan(0);
      let seq = 0;
      for (const u of updates) {
        expect(Object.keys(u).sort(), at).toEqual(["changes", "clientID", "seq"]);
        expect(u.clientID, `${at}: one client per push`).toBe(kind === "peer" ? step.peer : updates[0]!.clientID);
        expect(u.seq as number, `${at}: seq increases`).toBeGreaterThan(seq);
        seq = u.seq as number;
      }
      return;
    }
    case "server":
    case "fault": {
      const f = step.frame as Obj;
      expect(ROUTED, `${at}: a frame type the page routes`).toContain(f.type);
      if ("drop" in step) expect(step.drop, at).toBe("reply");
      if ("absent" in step) expect(Array.isArray(step.absent), at).toBe(true);
      if ("corrupt" in step) expect(isObj(step.corrupt), at).toBe(true);
      if (kind === "server") checkServerFrame(f, at);
      return;
    }
    case "event": {
      const ev = step.event as string;
      expect(Object.keys(EVENTS), at).toContain(ev);
      expect(Object.keys(step).filter((k) => k !== "event").sort(), at).toEqual([...EVENTS[ev]!].sort());
      if ("path" in step) expect(Object.keys(s.files), at).toContain(step.path);
      return;
    }
    case "choose":
      expect(["mine", "theirs"], at).toContain(step.choose);
      return;
    case "detach":
    case "sync404":
      expect(step[kind], at).toBe(true);
      return;
    case "expect-page": {
      const e = step.expect as Obj;
      for (const k of Object.keys(e)) expect(PAGE_EXPECT, `${at}: expect has no key ${k}`).toContain(k);
      if ("push" in e) expect(e.push, `${at}: push is checked only for null`).toBeNull();
      if (isObj(e.held)) {
        for (const fields of Object.values(e.held)) {
          for (const k of Object.keys(fields as Obj)) expect(HELD_FIELDS, at).toContain(k);
        }
      }
      if (isObj(e.question)) {
        for (const k of Object.keys(e.question)) expect(["why", "base", "unknownOutcome", "theirs"], at).toContain(k);
      }
      return;
    }
    case "expect-server": {
      const e = (step.expect as Obj).server as Obj;
      for (const k of ["path", "text", "version", "epoch", "receipts"]) expect(k in e, `${at}: expect.server needs ${k}`).toBe(true);
      for (const k of Object.keys(e)) expect(["path", "text", "version", "epoch", "receipts", "evict_floor"], at).toContain(k);
      expect(isObj(e.receipts), at).toBe(true);
      return;
    }
    default:
      return;
  }
}

function checkServerFrame(f: Obj, at: string): void {
  switch (f.type) {
    case "hello":
      expect(f.caps, `${at}: a conforming server announces durable-ack and lineage`).toEqual(["durable-ack", "lineage"]);
      return;
    case "snapshot":
      for (const k of ["doc", "version", "epoch", "reset", "landed"]) expect(k in f, `${at}: a named snapshot carries ${k}`).toBe(true);
      expect(["gap", "lineage", "first", "lost"], at).toContain(f.reset);
      if (f.reset === "lost") expect(f.landed, `${at}: lost is always unknown`).toBe("unknown");
      if (f.reset === "lost") expect(f.version, `${at}: lost restarts at version 0`).toBe(0);
      return;
    case "updates":
      for (const u of updatesOf(f)) {
        if (typeof u.clientID === "string" && u.clientID.startsWith("$")) expect("seq" in u, at).toBe(false);
        else expect(u.seq, `${at}: a named entry keeps its seq`).toBeTypeOf("number");
      }
      return;
    case "error":
      expect(f.reason, at).toBeTypeOf("string");
      return;
    default:
      expect(f.version, at).toBeTypeOf("number");
      expect(f.epoch, at).toBeTypeOf("string");
  }
}

// -------------------------------------------------------------- texts

/// Follows the server's texts by (epoch, version) as server frames, loads and
/// pushes reveal them, and each page's text where the fixture fixes it, and
/// applies every change set to the text it is meant for.
function checkTexts(s: Schedule): void {
  const hist = new Map<string, string>();
  const seen = new Map<string, Set<string>>();
  let head: { epoch: string; version: number } | null = null;
  const stores = new Map<string, { epoch: string; version: number }>();
  const pageText = new Map<string, string | undefined>();
  const copyText = new Map<string, string | undefined>();
  const key = (epoch: string, version: number) => `${epoch}@${version}`;

  const known = (epoch: string, version: number, at: string): string => {
    const t = hist.get(key(epoch, version));
    expect(t, `${at}: no text is known for ${key(epoch, version)}`).toBeTypeOf("string");
    return t!;
  };
  const record = (epoch: string, version: number, t: string, at: string): void => {
    const k = key(epoch, version);
    const old = hist.get(k);
    if (old !== undefined) expect(t, `${at}: the server held ${JSON.stringify(old)} at ${k}`).toBe(old);
    hist.set(k, t);
    if (!seen.has(k)) seen.set(k, new Set());
    seen.get(k)!.add(t);
    if (head === null || head.epoch !== epoch || version > head.version) head = { epoch, version };
  };
  /// A push the server takes when its version is the head: its texts go into
  /// the history unless another history already holds that version.
  const push = (f: Obj, at: string): void => {
    let t = known(f.epoch as string, f.version as number, at);
    let lands = true;
    updatesOf(f).forEach((u, i) => {
      t = applyChanges(t, u.changes, at);
      const k = key(f.epoch as string, (f.version as number) + i + 1);
      if (hist.has(k) && hist.get(k) !== t) lands = false;
      if (lands) record(f.epoch as string, (f.version as number) + i + 1, t, at);
    });
  };

  s.steps.forEach((step, i) => {
    const at = where(s, i);
    switch (kindOf(step)) {
      case "load": {
        const l = step.load as Obj;
        pageText.set(step.page as string, l.content as string);
        if ("authority_epoch" in l) record(l.authority_epoch as string, l.authority_version as number, l.content as string, at);
        return;
      }
      case "edit": {
        const t = pageText.get(step.page as string);
        expect(t, `${at}: an edit needs the page's text: put an expect with text before it`).toBeTypeOf("string");
        pageText.set(step.page as string, applyChanges(t!, step.edit, at));
        return;
      }
      case "attach": {
        const query = step.attach as Obj;
        if (step.raw !== true && "epoch" in query) {
          const texts = [...(seen.get(key(query.epoch as string, query.version as number)) ?? [])];
          expect(texts.map(sha256), `${at}: base_sha256 names a text the server held at that version`).toContain(query.base_sha256);
        }
        return;
      }
      case "send":
        if (step.drop === "before-server") {
          const f = step.send as Obj;
          let t = known(f.epoch as string, f.version as number, at);
          for (const u of updatesOf(f)) t = applyChanges(t, u.changes, at);
        } else push(step.send as Obj, at);
        return;
      case "peer":
        push(step.send as Obj, at);
        return;
      case "server":
      case "fault": {
        const f = step.frame as Obj;
        const p = (step.server ?? step.fault) as string;
        const fed = !(step.drop === "reply");
        if (fed) pageText.set(p, undefined);
        if (f.type === "snapshot" && "server" in step) record(f.epoch as string, f.version as number, f.doc as string, at);
        if (f.type === "updates") {
          const frames = "server" in step ? [f, corrupted(f, step.corrupt)] : [f];
          frames.forEach((frame, n) => {
            let t = known(frame.epoch as string, frame.version as number, at);
            updatesOf(frame).forEach((u, j) => {
              t = applyChanges(t, u.changes, at);
              if (n === 0 && "server" in step) record(frame.epoch as string, (frame.version as number) + j + 1, t, at);
            });
          });
        }
        return;
      }
      case "choose":
        pageText.set(step.page as string, undefined);
        return;
      case "save":
        copyText.set(step.save as string, pageText.get(step.page as string));
        return;
      case "restore":
        expect(copyText.has(step.restore as string), `${at}: restores a saved slot`).toBe(true);
        pageText.set(step.page as string, copyText.get(step.restore as string));
        return;
      case "event":
        if (step.event === "store-save") {
          expect(head, `${at}: a store holds a lineage`).not.toBeNull();
          stores.set(step.slot as string, head!);
        }
        if (step.event === "rewind") {
          const to = stores.get(step.slot as string);
          expect(to, `${at}: rewinds to a saved store`).toBeDefined();
          for (const k of [...hist.keys()]) {
            const [epoch, version] = [k.slice(0, k.lastIndexOf("@")), Number(k.slice(k.lastIndexOf("@") + 1))];
            if (epoch === to!.epoch && version > to!.version) hist.delete(k);
          }
          head = to!;
        }
        return;
      case "expect-page": {
        const e = step.expect as Obj;
        if ("text" in e) pageText.set(e.page as string, e.text as string);
        return;
      }
      case "expect-server": {
        const e = (step.expect as Obj).server as Obj;
        expect(known(e.epoch as string, e.version as number, at), `${at}: expect.server`).toBe(e.text);
        return;
      }
      default:
        return;
    }
  });
}

/// A placeholder is first named where the server names it, a load or a
/// server frame, so the server runner can bind it before anything sends it.
function checkPlaceholders(s: Schedule): void {
  const bound = new Set<string>();
  s.steps.forEach((step, i) => {
    const kind = kindOf(step);
    const names = placeholders(step);
    if (kind === "load" || kind === "server") for (const n of names) bound.add(n);
    else for (const n of names) expect(bound.has(n), `${where(s, i)}: ${n} is used before the server names it`).toBe(true);
  });
}

// Events after which no attachment is left.
const CLOSING = ["restart", "crash", "rewind", "reap", "drop-lineage"];

/// A conforming server answers an attach with hello before any other frame
/// and sends frames only to an attached page. An error, a detach and a
/// restore end the page's attachment; pages detach before a closing event.
function checkAttachments(s: Schedule): void {
  const attached = new Map<string, "hello" | "answered">();
  s.steps.forEach((step, i) => {
    const at = where(s, i);
    switch (kindOf(step)) {
      case "attach":
        attached.set(step.page as string, "hello");
        return;
      case "detach":
      case "restore":
        attached.delete(step.page as string);
        return;
      case "server": {
        const p = step.server as string;
        const f = step.frame as Obj;
        const state = attached.get(p);
        expect(state, `${at}: a server frame for page ${p}, which has no attachment`).toBeDefined();
        if (state === "hello") expect(f.type, `${at}: hello answers an attach first`).toBe("hello");
        else expect(f.type, `${at}: hello comes only first`).not.toBe("hello");
        if (f.type === "error") attached.delete(p);
        else attached.set(p, "answered");
        return;
      }
      case "event":
        if (CLOSING.includes(step.event as string)) {
          expect([...attached.keys()], `${at}: pages detach before ${String(step.event)}`).toEqual([]);
        }
        return;
      default:
        return;
    }
  });
}

describe("doc schedules fixture", () => {
  test("is a set of uniquely named schedules", () => {
    expect(typeof fixture.format).toBe("string");
    expect(Object.keys(fixture).sort()).toEqual(["format", "schedules"]);
    const names = fixture.schedules.map((s) => s.name);
    expect(new Set(names).size).toBe(names.length);
    expect(names.length).toBeGreaterThan(0);
  });

  test("every step has one known shape", () => {
    for (const s of fixture.schedules) checkShape(s);
  });

  test("every change set applies to the text it is meant for", () => {
    for (const s of fixture.schedules) checkTexts(s);
  });

  test("every placeholder is first named by the server", () => {
    for (const s of fixture.schedules) checkPlaceholders(s);
  });

  test("every attach is answered by hello first", () => {
    for (const s of fixture.schedules) checkAttachments(s);
  });

  test("faults exactly three hellos: two without caps and one with lineage alone", () => {
    const hellos = fixture.schedules.flatMap((s) => s.steps
      .filter((step) => kindOf(step) === "fault" && (step.frame as Obj).type === "hello")
      .map((step) => [s.name, JSON.stringify(step.frame)]));
    expect(hellos.sort()).toStrictEqual([
      ["reset-row1-crlf-snapshot", '{"type":"hello"}'],
      ["stop-hello-without-caps-then-older-snapshot", '{"type":"hello"}'],
      ["stop-sync-route-404", '{"type":"hello","caps":["lineage"]}'],
    ]);
  });

  test("a raw attach's hash is malformed only where the server would refuse it", () => {
    // The server reads hex in either case, so an uppercase hash is well formed.
    const raw = (hash: string): Schedule => ({
      name: "raw-attach", covers: ["a raw attach"], files: { "a.md": "a" }, ignore: DEFAULT_IGNORE,
      steps: [{ page: "p1", attach: { client: "c1", epoch: "@L1", version: 0, base_sha256: hash }, raw: true }],
    });
    expect(() => checkShape(raw(sha256("a")))).toThrow(/malformed/);
    expect(() => checkShape(raw(sha256("a").toUpperCase()))).toThrow(/malformed/);
    expect(() => checkShape(raw("G".repeat(64)))).not.toThrow();
    expect(() => checkShape(raw("Z".repeat(64)))).not.toThrow();
  });
});

// -------------------------------------------------------------- replica

/// Binds each placeholder to a value of its kind at first sight and checks
/// distinct names never share one.
class Binder {
  private readonly values = new Map<string, string>();

  value(name: string): string {
    let v = this.values.get(name);
    if (v === undefined) {
      const n = Number(name.slice(2));
      v = name[1] === "L" ? (0x5eed0000 + n).toString(16).padStart(32, "0") : String(1765800000000000000n + BigInt(n));
      for (const [other, value] of this.values) expect(value, `${name} and ${other} bind distinct values`).not.toBe(v);
      this.values.set(name, v);
    }
    return v;
  }

  sub<T extends Json>(x: T): T {
    if (typeof x === "string") return (PLACEHOLDER.test(x) ? this.value(x) : x) as T;
    if (Array.isArray(x)) return x.map((v) => this.sub(v)) as T;
    if (isObj(x)) return Object.fromEntries(Object.entries(x).map(([k, v]) => [k, this.sub(v)])) as T;
    return x;
  }
}

interface Outcome {
  replica: Replica;
  viewChange: ChangeSet | null;
  outcome: string;
}

/// The replica's invariants after every operation: T is S with the queue
/// applied in order, a replica with no S queues nothing, a question stays
/// open only while T and theirs differ as text, and every text holds the
/// lines it spells.
function holds(r: Replica, at: string): void {
  const texts = [r.state.doc, r.synced, r.question?.theirs.text].filter((t): t is Text => t != null);
  for (const t of texts) expect(t.lines, `${at}: a text holds the lines it spells`).toBe(t.toString().split("\n").length);
  if (r.question !== null) {
    expect(r.state.doc.toString(), `${at}: a question with T equal to theirs`).not.toBe(r.question.theirs.text.toString());
  }
  const queue = queueOf(r);
  if (r.synced === null) {
    expect(queue, `${at}: no S, no queue`).toEqual([]);
    return;
  }
  let t = r.synced;
  for (const u of queue) t = u.changes.apply(t);
  expect(replicaText(r), `${at}: T is S with the queue applied`).toBe(t.toString());
}

function runSchedule(s: Schedule): void {
  const b = new Binder();
  const pages = new Map<string, Replica>();
  const last = new Map<string, { outcome: string | null; viewChange: Json }>();
  const copies = new Map<string, ReplicaCopy>();
  let skipped = 0;
  let ran = 0;

  const page = (p: string, at: string): Replica => {
    const r = pages.get(p);
    expect(r, `${at}: page ${p} exists`).toBeDefined();
    return r!;
  };
  const commit = (p: string, step: Outcome, at: string): void => {
    pages.set(p, step.replica);
    last.set(p, { outcome: step.outcome, viewChange: (step.viewChange?.toJSON() ?? null) as Json });
    holds(step.replica, at);
  };
  const feed = (p: string, frame: Obj, at: string): void => {
    const r = page(p, at);
    switch (frame.type) {
      case "hello":
        commit(p, noteHello(r, frame.caps as string[] | undefined), at);
        return;
      case "updates": {
        const f = frame as unknown as UpdatesFrame;
        commit(p, r.attachedClient === null ? applyResume(r, f) : receiveUpdates(r, f), at);
        return;
      }
      case "snapshot":
        // The fixture writes a snapshot as the fields the reset table reads; the server sends them inside the rest of its envelope, which the replica requires.
        commit(p, applyReset(r, { ...SNAPSHOT_ENVELOPE, ...frame } as unknown as SnapshotFrame), at);
        return;
      case "error":
        commit(p, noteError(r, frame.reason as string), at);
        return;
      case "push-ok":
      case "push-stale":
        commit(p, noteServerFrame(r, frame as unknown as PushOkFrame | PushStaleFrame), at);
        return;
      default:
        throw new Error(`${at}: no route for ${String(frame.type)}`);
    }
  };

  s.steps.forEach((step, i) => {
    const at = where(s, i);
    const kind = kindOf(step);
    const p = step.page as string;
    switch (kind) {
      case "load": {
        const l = b.sub(step.load as Obj);
        const load: ReplicaLoad = {
          workspaceWindow: true,
          draft: false,
          editableText: true,
          content: l.content as string,
          authorityEpoch: (l.authority_epoch as string | undefined) ?? null,
          authorityVersion: l.authority_version as number | null,
          mtimeNs: (l.mtime_ns as string | undefined) ?? null,
          maxEditableBytes: l.max_editable_bytes as number,
        };
        expect(isReplicaEligible(load), `${at}: the load is eligible`).toBe(true);
        const r = loadReplica(load, step.client as string);
        pages.set(p, r);
        last.set(p, { outcome: null, viewChange: null });
        holds(r, at);
        break;
      }
      case "edit":
        commit(p, applyLocalTransaction(page(p, at), ChangeSet.fromJSON(step.edit)), at);
        break;
      case "attach": {
        const out = beginAttach(page(p, at));
        if (step.raw !== true) expect(out.query, `${at}: the attach query`).toStrictEqual(b.sub(step.attach as Obj));
        commit(p, out, at);
        break;
      }
      case "send": {
        const out = buildPushBatch(page(p, at), OPEN_BOUNDS);
        expect(out.batch, `${at}: the push`).toStrictEqual(b.sub(step.send as Obj));
        commit(p, out, at);
        break;
      }
      case "server":
        if (step.drop === "reply") {
          page(step.server as string, at);
          b.sub(step.frame);
          skipped += 1;
          return;
        }
        feed(step.server as string, corrupted(b.sub(step.frame as Obj), step.corrupt), at);
        break;
      case "fault":
        feed(step.fault as string, b.sub(step.frame as Obj), at);
        break;
      case "detach":
        commit(p, noteDetached(page(p, at)), at);
        break;
      case "save":
        copies.set(step.save as string, JSON.parse(JSON.stringify(serializeForRecovery(page(p, at)))) as ReplicaCopy);
        break;
      case "restore": {
        const copy = copies.get(step.restore as string);
        expect(copy, `${at}: a saved copy`).toBeDefined();
        const r = restoreFromRecovery(structuredClone(copy!), step.client as string);
        pages.set(p, r);
        last.set(p, { outcome: null, viewChange: null });
        holds(r, at);
        break;
      }
      case "choose": {
        const out = resolveQuestion(page(p, at), step.choose as "mine" | "theirs");
        if ("notChosen" in step) expect(out.notChosen, `${at}: notChosen`).toBe(b.sub(step.notChosen));
        commit(p, out, at);
        break;
      }
      case "sync404":
        commit(p, noteSyncRoute404(page(p, at)), at);
        break;
      case "expect-page":
        checkPage(b.sub(step.expect as Obj), page((step.expect as Obj).page as string, at), last.get((step.expect as Obj).page as string)!, at);
        break;
      case "peer":
      case "event":
      case "expect-server":
        skipped += 1;
        return;
    }
    ran += 1;
  });
  expect(ran + skipped).toBe(s.steps.length);
}

function checkPage(e: Obj, r: Replica, last: { outcome: string | null; viewChange: Json }, at: string): void {
  const m = (k: string) => `${at}: ${k}`;
  if ("text" in e) expect(replicaText(r), m("text")).toBe(e.text);
  if ("synced" in e) expect(r.synced?.toString() ?? null, m("synced")).toBe(e.synced);
  if ("base" in e) expect(r.base, m("base")).toStrictEqual(e.base);
  if ("queue" in e) expect(queueOf(r).map((u) => [u.client, u.seq]), m("queue")).toStrictEqual(e.queue);
  if ("nextSeq" in e) expect(r.nextSeq, m("nextSeq")).toBe(e.nextSeq);
  if ("attachedClient" in e) expect(r.attachedClient, m("attachedClient")).toBe(e.attachedClient);
  if ("pendingReset" in e) expect(r.pendingReset, m("pendingReset")).toBe(e.pendingReset);
  if ("poisoned" in e) expect(r.poisoned, m("poisoned")).toBe(e.poisoned);
  if ("stopped" in e) expect(r.stopped, m("stopped")).toBe(e.stopped);
  if ("needsReattach" in e) expect(needsReattach(r), m("needsReattach")).toBe(e.needsReattach);
  if ("outcome" in e) expect(last.outcome, m("outcome")).toBe(e.outcome);
  if ("viewChange" in e) expect(last.viewChange, m("viewChange")).toStrictEqual(e.viewChange);
  if ("push" in e) expect(buildPushBatch(r, OPEN_BOUNDS).batch, m("push")).toBeNull();
  if ("held" in e) {
    const want = e.held as Obj;
    expect([...r.held.keys()].sort(), m("held ids")).toStrictEqual(Object.keys(want).sort());
    for (const [id, fields] of Object.entries(want)) {
      const h = r.held.get(id) as unknown as Record<string, unknown>;
      for (const [k, v] of Object.entries(fields as Obj)) expect(h[k], m(`held ${id}.${k}`)).toStrictEqual(v);
    }
  }
  if ("question" in e) {
    const want = e.question as Obj | null;
    if (want === null) {
      expect(r.question, m("question")).toBeNull();
    } else {
      const got = r.question;
      expect(got, m("question")).not.toBeNull();
      if ("why" in want) expect(got!.why, m("question.why")).toBe(want.why);
      if ("unknownOutcome" in want) expect(got!.unknownOutcome, m("question.unknownOutcome")).toBe(want.unknownOutcome);
      if (typeof want.base === "boolean") expect(got!.base !== null, m("question.base")).toBe(want.base);
      else if ("base" in want) expect(got!.base?.toString() ?? null, m("question.base")).toBe(want.base);
      if ("theirs" in want) {
        const t = got!.theirs;
        expect({ epoch: t.epoch, version: t.version, text: t.text.toString() }, m("question.theirs")).toStrictEqual(want.theirs);
      }
    }
  }
}

describe("doc schedules through the replica", () => {
  for (const s of fixture.schedules) {
    test(s.name, () => runSchedule(s));
  }
});
