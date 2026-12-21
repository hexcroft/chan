import { describe, expect, it } from "vitest";
import { ChangeSet, type ChangeSpec } from "@codemirror/state";
import {
  applyLocalTransaction,
  applyResume,
  beginAttach,
  buildPushBatch,
  loadReplica,
  noteHello,
  queueOf,
  receiveUpdates,
  replicaText,
  type PushBounds,
  type Replica,
} from "./replica";
import type { PushFrame, UpdateJson } from "./wire";

const L1 = "1".repeat(32);
const MiB = 1024 * 1024;
const CAP = 2097152;
const encoder = new TextEncoder();

/// UTF-8 bytes, counted apart from the replica's own counter.
function bytes(s: string): number {
  return encoder.encode(s).length;
}

const socketWrap = (push: PushFrame): string => JSON.stringify(push);

/// The sync request around a push, with the envelope fields the page sends.
const syncWrap = (push: PushFrame): string => JSON.stringify({
  path: "notes/\u00e9t\u00e9 \u20ac\u{1F600}.md", w: "main", h: "holder-1", client: "c1", epoch: L1, version: 1,
  base_sha256: "ab".repeat(32), flush: true, push,
});

/// Request bounds with a text budget that does not bind: what these cases
/// measure is the request.
const SOCKET: PushBounds = { maxEditableBytes: 64 * MiB, target: 8 * MiB, ceiling: 16 * MiB - 1, wrap: socketWrap };
const SYNC: PushBounds = { maxEditableBytes: 64 * MiB, target: 64 * MiB, ceiling: 64 * MiB, wrap: syncWrap };
const UNBOUNDED: PushBounds = { maxEditableBytes: Infinity, target: Infinity, ceiling: Infinity, wrap: socketWrap };

/// Text whose escaped JSON is about `json` bytes and many times its UTF-8
/// size: a control character escapes to six bytes. The tail is one, two,
/// three and four UTF-8 bytes per character, which the JSON keeps as is.
function bulk(json: number): string {
  return "\u0001".repeat(Math.floor((json - 9) / 6)) + "\u00e9\u20ac\u{1F600}";
}

function loaded(content: string): Replica {
  return loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: CAP,
  }, "c1");
}

function attached(r: Replica): Replica {
  const s = noteHello(beginAttach(r).replica, ["lineage"]).replica;
  return applyResume(s, { type: "updates", version: s.base!.version, epoch: L1, updates: [] }).replica;
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return applyLocalTransaction(r, ChangeSet.of(spec, r.state.doc.length)).replica;
}

/// Appends each insert as one update.
function appended(r: Replica, inserts: readonly string[]): Replica {
  for (const insert of inserts) r = edit(r, { from: r.state.doc.length, insert });
  return r;
}

/// The bytes one appended update adds to a request: its JSON and a comma.
function appendCost(len: number, insert: string, seq: number): number {
  return bytes(JSON.stringify({ clientID: "c1", changes: ChangeSet.of({ from: len, insert }, len).toJSON(), seq })) + 1;
}

/// The bytes of the request that carries all of `r`'s head run.
function wholeRequest(r: Replica, wrap: (push: PushFrame) => string): number {
  return bytes(wrap(buildPushBatch(r, { ...UNBOUNDED, wrap }).batch!));
}

function seqs(batch: PushFrame | null): number[] {
  return batch?.updates.map((u) => u.seq) ?? [];
}

function echoed(r: Replica, count: number): Replica {
  const echoes: UpdateJson[] = queueOf(r).slice(0, count).map((u) => ({ clientID: u.client, changes: u.changes.toJSON(), seq: u.seq }));
  return receiveUpdates(r, { type: "updates", version: r.base!.version, epoch: L1, updates: echoes }).replica;
}

describe("request size", () => {
  it("fills a socket push to exactly 8 MiB and splits one byte past it", () => {
    // S and the first update carry characters of every UTF-8 width; the
    // second is padded to bring the request to exactly 8 MiB.
    const first = appended(attached(loaded("\u00e9\u20ac\u{1F600}")), [bulk(4 * MiB)]);
    const len = first.state.doc.length;
    const fill = bulk(3 * MiB);
    const pad = 8 * MiB - wholeRequest(first, socketWrap) - appendCost(len, fill, 2);
    const at = (extra: number) => appended(first, [fill + "a".repeat(pad + extra), "z"]);

    const exact = buildPushBatch(at(0), SOCKET);
    expect(exact.outcome).toBe("sent");
    expect(seqs(exact.batch)).toEqual([1, 2]);
    expect(bytes(socketWrap(exact.batch!))).toBe(8 * MiB);
    expect(exact.replica.held.get("c1")?.sentUpTo).toBe(2);

    const over = buildPushBatch(at(1), SOCKET);
    expect(over.outcome).toBe("sent");
    expect(seqs(over.batch)).toEqual([1]);
    expect(over.replica.held.get("c1")?.sentUpTo).toBe(1);
  }, 30_000);

  it("lets one update alone go past 8 MiB up to 16 MiB - 1, and refuses it at 16 MiB", () => {
    const start = attached(loaded("\u00e9\u20ac\u{1F600}"));
    const len = start.state.doc.length;
    const fill = bulk(15 * MiB);
    const empty = bytes(socketWrap({ type: "push", version: 1, epoch: L1, updates: [] }));
    const pad = 16 * MiB - 1 - empty - (appendCost(len, fill, 1) - 1);
    const at = (extra: number) => appended(start, [fill + "a".repeat(pad + extra), "z"]);

    const below = at(0);
    const alone = buildPushBatch(below, SOCKET);
    expect(alone.outcome).toBe("sent");
    expect(seqs(alone.batch)).toEqual([1]);
    expect(bytes(socketWrap(alone.batch!))).toBe(16 * MiB - 1);
    const next = buildPushBatch(echoed(alone.replica, 1), SOCKET);
    expect(seqs(next.batch)).toEqual([2]);

    const r = at(1);
    const refused = buildPushBatch(r, SOCKET);
    expect(refused).toMatchObject({ outcome: "too-large-frame", batch: null, blocking: { client: "c1", seq: 1 } });
    expect(refused.replica).toBe(r);
    expect(refused.replica.held.get("c1")?.sentUpTo).toBe(0);
    // A sync request holds it, with what follows.
    const synced = buildPushBatch(r, SYNC);
    expect(synced.outcome).toBe("sent");
    expect(seqs(synced.batch)).toEqual([1, 2]);
  }, 30_000);

  it("fills a sync request, envelope included, to exactly 64 MiB and splits one byte past it", () => {
    const inserts = Array.from({ length: 7 }, () => bulk(9 * MiB));
    const fixed = appended(attached(loaded("\u00e9\u20ac\u{1F600}")), inserts);
    const len = fixed.state.doc.length;
    const fill = bulk(MiB / 2);
    const pad = 64 * MiB - wholeRequest(fixed, syncWrap) - appendCost(len, fill, 8);
    const at = (extra: number) => appended(fixed, [fill + "a".repeat(pad + extra)]);

    const exact = buildPushBatch(at(0), SYNC);
    expect(exact.outcome).toBe("sent");
    expect(seqs(exact.batch)).toEqual([1, 2, 3, 4, 5, 6, 7, 8]);
    expect(bytes(syncWrap(exact.batch!))).toBe(64 * MiB);
    // The same batch is past the socket's size, which stops after one.
    expect(seqs(buildPushBatch(at(0), SOCKET).batch)).toEqual([1]);

    const over = buildPushBatch(at(1), SYNC);
    expect(seqs(over.batch)).toEqual([1, 2, 3, 4, 5, 6, 7]);
  }, 60_000);

  it("counts the envelope: the same updates fit a bare push and not a larger request", () => {
    const r = appended(attached(loaded("ab")), ["c", "d", "e"]);
    const target = wholeRequest(r, socketWrap);
    const bounds = (wrap: (push: PushFrame) => string): PushBounds => ({ maxEditableBytes: CAP, target, ceiling: target, wrap });
    expect(seqs(buildPushBatch(r, bounds(socketWrap)).batch)).toEqual([1, 2, 3]);
    expect(seqs(buildPushBatch(r, bounds(syncWrap)).batch)).toEqual([]);
    expect(buildPushBatch(r, bounds(syncWrap))).toMatchObject({ outcome: "too-large-frame", blocking: { client: "c1", seq: 1 } });
    const roomy = bytes(syncWrap(buildPushBatch(r, bounds(socketWrap)).batch!));
    expect(seqs(buildPushBatch(r, { ...bounds(syncWrap), target: roomy, ceiling: roomy }).batch)).toEqual([1, 2, 3]);
    expect(seqs(buildPushBatch(r, { ...bounds(syncWrap), target: roomy - 1, ceiling: roomy - 1 }).batch)).toEqual([1, 2]);
  });
});

describe("whole updates and the sent bound", () => {
  it("splits only between updates and never lowers the sent bound on a shorter retry", () => {
    const r = appended(attached(loaded("ab")), ["c", "d", "e"]);
    const all = buildPushBatch(r, SOCKET);
    expect(seqs(all.batch)).toEqual([1, 2, 3]);
    expect(all.replica.held.get("c1")?.sentUpTo).toBe(3);

    const one = bytes(socketWrap({ ...all.batch!, updates: all.batch!.updates.slice(0, 1) }));
    const two = bytes(socketWrap({ ...all.batch!, updates: all.batch!.updates.slice(0, 2) }));
    const tight = (target: number): PushBounds => ({ ...SOCKET, target, ceiling: target });
    expect(seqs(buildPushBatch(r, tight(two)).batch)).toEqual([1, 2]);
    expect(seqs(buildPushBatch(r, tight(two - 1)).batch)).toEqual([1]);

    const retry = buildPushBatch(all.replica, tight(one));
    expect(retry.outcome).toBe("sent");
    expect(seqs(retry.batch)).toEqual([1]);
    expect(retry.replica.held.get("c1")?.sentUpTo).toBe(3);
    expect(retry.replica.held).toBe(all.replica.held);
    expect(retry.replica.revision).toBe(all.replica.revision);
  });

  it("carries the rest once the prefix is confirmed", () => {
    const r = appended(attached(loaded("ab")), ["c", "d", "e"]);
    const full = bytes(socketWrap(buildPushBatch(r, SOCKET).batch!));
    const first = buildPushBatch(r, { ...SOCKET, target: full - 1, ceiling: full - 1 });
    expect(seqs(first.batch)).toEqual([1, 2]);
    const rest = buildPushBatch(echoed(first.replica, 2), SOCKET);
    expect(rest.batch).toMatchObject({ version: 3, updates: [{ seq: 3 }] });
  });
});

describe("the text budget", () => {
  // S is 699050 three-byte characters and one ASCII one: one byte under
  // the budget, in a third as many UTF-16 units.
  const S = "\u20ac".repeat(699050) + "a";

  it("measures each text a push passes through in UTF-8 bytes, deletions included", () => {
    expect(bytes(S)).toBe(CAP - 1);
    // Deleting two characters frees six bytes; the insert then takes seven.
    const base = edit(attached(loaded(S)), { from: 0, to: 2 });
    const fits = edit(base, { from: 0, insert: "\u{1F600}\u20ac" });
    expect(bytes(replicaText(fits))).toBe(CAP);
    const sent = buildPushBatch(fits, { ...SOCKET, maxEditableBytes: CAP });
    expect(sent.outcome).toBe("sent");
    expect(seqs(sent.batch)).toEqual([1, 2]);

    const over = edit(base, { from: 0, insert: "\u{1F600}\u20aca" });
    const prefix = buildPushBatch(over, { ...SOCKET, maxEditableBytes: CAP });
    expect(seqs(prefix.batch)).toEqual([1]);
    const refused = buildPushBatch(echoed(prefix.replica, 1), { ...SOCKET, maxEditableBytes: CAP });
    expect(refused).toMatchObject({ outcome: "too-large-text", batch: null, blocking: { client: "c1", seq: 2 } });
  });

  it("refuses an update whose text is over even when a later one brings T back under", () => {
    const paste = "p".repeat(CAP);
    let r = edit(attached(loaded("a\nb")), { from: 3, insert: paste });
    r = edit(r, { from: 3, to: 3 + paste.length });
    expect(replicaText(r)).toBe("a\nb");
    const refused = buildPushBatch(r, { ...SOCKET, maxEditableBytes: CAP });
    expect(refused).toMatchObject({ outcome: "too-large-text", batch: null, blocking: { client: "c1", seq: 1 } });
    expect(refused.replica).toBe(r);
    expect(refused.replica.held.get("c1")?.sentUpTo).toBe(0);
    expect(queueOf(refused.replica).map((u) => u.seq)).toEqual([1, 2]);
  });

  it("measures each update against the text the one before it left, not against S", () => {
    // S is two two-byte characters. c1/1 turns them into two ASCII ones; c1/2 replaces the first of those with three two-byte ones. Against its own text c1/2 leaves 7 bytes; measured against S it would free 2 bytes rather than 1 and leave 6.
    let r = edit(attached(loaded("\u00e9\u00e9")), { from: 0, to: 2, insert: "xx" });
    r = edit(r, { from: 0, to: 1, insert: "\u00e9\u00e9\u00e9" });
    expect(bytes(replicaText(r))).toBe(7);
    const prefix = buildPushBatch(r, { ...SOCKET, maxEditableBytes: 6 });
    expect(prefix.outcome).toBe("sent");
    expect(seqs(prefix.batch)).toEqual([1]);
    expect(prefix.replica.held.get("c1")?.sentUpTo).toBe(1);
    expect(seqs(buildPushBatch(r, { ...SOCKET, maxEditableBytes: 7 }).batch)).toEqual([1, 2]);
  });

  it("checks the text before the request size", () => {
    const paste = "\u0001".repeat(CAP + 1);
    const r = edit(attached(loaded("")), { from: 0, insert: paste });
    expect(buildPushBatch(r, { ...SOCKET, maxEditableBytes: CAP, target: 100, ceiling: 100 }).outcome).toBe("too-large-text");
  });
});
