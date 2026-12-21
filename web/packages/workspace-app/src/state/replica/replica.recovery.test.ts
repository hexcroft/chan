import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  buildPushBatch,
  loadReplica,
  markRecoveryStored,
  noteHello,
  queueOf,
  receiveUpdates,
  replicaText,
  restoreFromRecovery,
  serializeForRecovery,
  type Replica,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import { sha256Hex } from "./sha256";
import type { Landed, ResetReason, UpdateJson, UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const L2 = "2".repeat(32);

/// A text's lines are the ones its string spells: no line holds an LF.
function spelled(t: Text): void {
  expect(t.lines).toBe(t.toString().split("\n").length);
}

/// The replica's invariants: T is S with the queue applied in order, a
/// replica with no S holds no queue, a question stays open only while T and
/// theirs differ as text, and every text holds the lines it spells.
function holds(r: Replica): Replica {
  spelled(r.state.doc);
  if (r.synced !== null) spelled(r.synced);
  if (r.question !== null) {
    spelled(r.question.theirs.text);
    expect(r.state.doc.toString()).not.toBe(r.question.theirs.text.toString());
  }
  const queue = queueOf(r);
  if (r.synced === null) {
    expect(queue).toEqual([]);
    return r;
  }
  let t = r.synced;
  for (const u of queue) t = u.changes.apply(t);
  expect(t.toString()).toBe(replicaText(r));
  return r;
}

function ok<S extends { replica: Replica }>(step: S): S {
  holds(step.replica);
  return step;
}

function loaded(content: string, base: { epoch: string; version: number } | null, mtimeNs: string | null = "100"): Replica {
  return holds(loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: base?.epoch ?? null, authorityVersion: base?.version ?? null, mtimeNs, maxEditableBytes: 2097152,
  }, "c1"));
}

function frame(version: number, epoch: string, updates: UpdateJson[]): UpdatesFrame {
  return { type: "updates", version, epoch, updates };
}

function attaching(r: Replica): Replica {
  return ok(noteHello(ok(beginAttach(r)).replica, ["lineage"])).replica;
}

function attached(r: Replica): Replica {
  const s = attaching(r);
  return ok(applyResume(s, frame(s.base!.version, s.base!.epoch, []))).replica;
}

function answer(r: Replica, doc: string, version: number, epoch: string, reset: ResetReason, landed: Landed) {
  return ok(applyReset(attaching(r), { type: "snapshot", path: "n.md", doc, version, epoch, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset, landed }));
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return ok(applyLocalTransaction(r, ChangeSet.of(spec, r.state.doc.length))).replica;
}

function restore(r: Replica, id: string): Replica {
  return holds(restoreFromRecovery(serializeForRecovery(r), id));
}

describe("recovery copies", () => {
  it("round-trip the queue, mapped-empty updates included", () => {
    let r = attached(loaded("abcde", { epoch: L1, version: 1 }));
    r = edit(r, { from: 2, to: 3 });
    r = edit(r, { from: 0, insert: "Q" });
    r = ok(receiveUpdates(r, frame(1, L1, [{ clientID: "p", changes: ChangeSet.of({ from: 1, to: 4 }, 5).toJSON() }]))).replica;
    const copy = serializeForRecovery(r);
    expect(copy).toEqual({
      format: 2, clientId: "c1", nextSeq: 3,
      held: { c1: { minted: 2, sentUpTo: 0, landedUpTo: 0, landedEpoch: null } },
      base: { epoch: L1, version: 2 }, synced: "ae", token: "100",
      queue: [{ client: "c1", seq: 1, changes: [2] }, { client: "c1", seq: 2, changes: [[0, "Q"], 2] }],
      text: null, pendingReset: false, poisoned: false, question: null,
    });
    const back = holds(restoreFromRecovery(JSON.parse(JSON.stringify(copy)), "c2"));
    expect(replicaText(back)).toBe("Qae");
    expect(back.base).toEqual({ epoch: L1, version: 2 });
    expect(queueOf(back).map((u) => [u.client, u.seq, u.changes.toJSON()])).toEqual([["c1", 1, [2]], ["c1", 2, [[0, "Q"], 2]]]);
    const sent = ok(buildPushBatch(attached(back), OPEN_BOUNDS));
    expect(sent.batch?.updates.map((u) => u.seq)).toEqual([1, 2]);
  });

  it("take a fresh allocator and inherit every held id, counting its queue as sent", () => {
    let r = attached(loaded("abc", { epoch: L1, version: 1 }));
    r = edit(r, { from: 3, insert: "d" });
    r = ok(buildPushBatch(r, OPEN_BOUNDS)).replica;
    r = ok(receiveUpdates(r, frame(1, L1, [{ clientID: "c1", changes: queueOf(r)[0].changes.toJSON(), seq: 1 }]))).replica;
    r = edit(r, { from: 4, insert: "e" });
    const back = restore(r, "c2");
    expect(back.clientId).toBe("c2");
    expect(back.nextSeq).toBe(1);
    expect([...back.held]).toEqual([
      ["c1", { minted: 2, sentUpTo: 2, landedUpTo: 1, landedEpoch: L1, inherited: true }],
      ["c2", { minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: null, inherited: false }],
    ]);
    const next = edit(back, { from: 5, insert: "f" });
    expect(queueOf(next).map((u) => [u.client, u.seq])).toEqual([["c1", 2], ["c2", 1]]);
    // The lost page may have pushed c1/2, so its echo is taken.
    const echoed = ok(receiveUpdates(attached(next), frame(2, L1, [{ clientID: "c1", changes: [4, [0, "e"]], seq: 2 }])));
    expect(echoed.outcome).toBe("applied");
    expect(echoed.replica.held.get("c1")).toMatchObject({ landedUpTo: 2, landedEpoch: L1 });
  });

  it("keep a held id spelled __proto__ through JSON, so its echo still reads as own", () => {
    const lost = edit(attached(holds(loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: "a",
      authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
    }, "__proto__"))), { from: 1, insert: "X" });
    const copy = JSON.parse(JSON.stringify(serializeForRecovery(lost)));
    expect(Object.keys(copy.held)).toEqual(["__proto__"]);
    const back = holds(restoreFromRecovery(copy, "B"));
    expect([...back.held.keys()]).toEqual(["__proto__", "B"]);
    expect(back.held.get("__proto__")).toMatchObject({ minted: 1, sentUpTo: 1, inherited: true });
    const r = attaching(back);
    const res = ok(applyResume(r, frame(1, L1, [{ clientID: "__proto__", changes: [1, [0, "X"]], seq: 1 }])));
    expect(res.outcome).toBe("resumed");
    expect(replicaText(res.replica)).toBe("aX");
    expect(res.replica.synced?.toString()).toBe("aX");
    expect(queueOf(res.replica)).toEqual([]);
  });

  it("restore a copy holding only its text as plain text that takes edits unnumbered", () => {
    const stopped = ok(noteHello(edit(loaded("abc", { epoch: L1, version: 1 }), { from: 0, insert: "X" }), undefined)).replica;
    const copy = serializeForRecovery(stopped);
    expect(copy).toMatchObject({ base: null, synced: null, queue: [], text: "Xabc", question: null, token: "100" });
    const back = holds(restoreFromRecovery(copy, "c2"));
    expect([back.base, back.synced, back.stopped, back.question]).toEqual([null, null, null, null]);
    expect(replicaText(back)).toBe("Xabc");
    const typed = ok(applyLocalTransaction(back, ChangeSet.of({ from: 4, insert: "!" }, 4)));
    expect(typed.outcome).toBe("plain");
    expect(typed.replica.nextSeq).toBe(1);
    expect(ok(beginAttach(typed.replica)).query).toEqual({ client: "c2", mtime_ns: "100" });
    const res = answer(typed.replica, "Xabc!", 4, L1, "first", 0);
    expect(res.outcome).toBe("adopted");
    expect(res.replica.base).toEqual({ epoch: L1, version: 4 });
  });

  it("restore a question over its text, never over S, and ask again", () => {
    let r = attached(loaded("a", { epoch: L1, version: 1 }));
    r = edit(r, { from: 1, insert: "X" });
    r = answer(r, "b", 4, L2, "lineage", 0).replica;
    const copy = serializeForRecovery(r);
    expect(copy).toMatchObject({
      synced: null, text: "aX", queue: [],
      question: { why: "lineage", base: "a", theirs: { epoch: L2, version: 4, text: "b" }, unknownOutcome: false },
    });
    const back = holds(restoreFromRecovery(copy, "c2"));
    expect(replicaText(back)).toBe("aX");
    expect(back.synced).toBeNull();
    expect(back.question?.base?.toString()).toBe("a");
    expect(ok(beginAttach(back)).query).toEqual({ client: "c2", epoch: L2, version: 4, base_sha256: sha256Hex("b") });
    // A second crash while asking, after a local edit, keeps the edit.
    const crashed = restore(edit(back, { from: 2, insert: "Y" }), "c3");
    expect(replicaText(crashed)).toBe("aXY");
    const again = answer(crashed, "bc", 5, L2, "gap", 0);
    expect(again.outcome).toBe("refreshed");
    expect(again.replica.question?.unknownOutcome).toBe(true);
    expect(replicaText(again.replica)).toBe("aXY");
  });

  it("restore a question over its text even when the copy also names a synced text", () => {
    const back = holds(restoreFromRecovery({
      format: 2, clientId: "c1", nextSeq: 2,
      held: { c1: { minted: 1, sentUpTo: 1, landedUpTo: 0, landedEpoch: null } },
      base: { epoch: L1, version: 1 }, synced: "a", token: null,
      queue: [{ client: "c1", seq: 1, changes: [1, [0, "X"]] }], text: "aXY", pendingReset: false, poisoned: false,
      question: { why: "conflict", base: "a", theirs: { epoch: L1, version: 3, text: "b" }, unknownOutcome: false },
    }, "c2"));
    expect(replicaText(back)).toBe("aXY");
    expect([back.base, back.synced]).toEqual([null, null]);
    expect(back.question?.theirs.text.toString()).toBe("b");
  });

  it("restore unstored, since no copy names the fresh allocator yet", () => {
    const r = attached(loaded("abc", { epoch: L1, version: 1 }));
    expect([r.revision, r.storedRevision]).toEqual([0, 0]);
    const back = restore(r, "c2");
    expect(back.storedRevision).toBeLessThan(back.revision);
    expect(ok(markRecoveryStored(back, back.revision + 1)).outcome).toBe("ignored");
    const stored = ok(markRecoveryStored(back, back.revision));
    expect(stored.outcome).toBe("stored");
    expect(stored.replica.storedRevision).toBe(stored.replica.revision);
  });

  it("restore a copy saved before the first attach at version 0 with its token", () => {
    const lost = edit(loaded("a", null, "77"), { from: 1, insert: "X" });
    const copy = serializeForRecovery(lost);
    expect(copy).toMatchObject({ base: null, synced: "a", token: "77", queue: [{ client: "c1", seq: 1 }] });
    const back = holds(restoreFromRecovery(copy, "c2"));
    expect([back.base, back.token]).toEqual([null, "77"]);
    expect(replicaText(back)).toBe("aX");
    expect(ok(beginAttach(back)).query).toEqual({ client: "c1", mtime_ns: "77" });
    expect(ok(applyResume(attaching(back), frame(0, L1, []))).outcome).toBe("resync");
    const res = answer(back, "a", 3, L1, "first", 0);
    expect(res.outcome).toBe("push");
    expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toMatchObject({ version: 3, epoch: L1, updates: [{ clientID: "c1", seq: 1 }] });
  });

  it("bring back a pending reset and poison, which force a snapshot that asks", () => {
    let r = attached(loaded("ab", { epoch: L1, version: 1 }));
    r = edit(r, { from: 0, insert: "X" });
    r = ok(receiveUpdates(r, frame(1, L1, [{ clientID: "c1", changes: [[0, "X"], 2], seq: 1 }]))).replica;
    expect([r.pendingReset, r.poisoned]).toEqual([true, true]);
    const back = restore(r, "c2");
    expect([back.pendingReset, back.poisoned]).toEqual([true, true]);
    expect(ok(beginAttach(back)).query).toEqual({
      client: "c1", epoch: L1, version: 1, base_sha256: sha256Hex("ab"), snapshot: 1,
    });
    const res = answer(back, "abc", 2, L1, "gap", 0);
    expect(res.outcome).toBe("asked");
    expect(res.replica.question).toMatchObject({ why: "unknown-outcome", unknownOutcome: true });
    expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([false, false]);
  });
});
