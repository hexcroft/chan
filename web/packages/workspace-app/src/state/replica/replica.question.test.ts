import { describe, expect, it } from "vitest";
import { ChangeSet, type ChangeSpec } from "@codemirror/state";
import {
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  buildPushBatch,
  loadReplica,
  noteHello,
  queueOf,
  receiveUpdates,
  replicaText,
  resolveQuestion,
  restoreFromRecovery,
  serializeForRecovery,
  type Replica,
  type ResetOutcome,
  type Step,
} from "./replica";
import { lineChange } from "./lines";
import { sha256Hex } from "./sha256";
import type { Landed, ResetReason, UpdateJson, UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const L2 = "2".repeat(32);
const L3 = "3".repeat(32);

/// The replica's invariant: T is S with the queue applied in order, and a
/// replica with no S holds no queue.
function holds(r: Replica): Replica {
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

function live(content: string): Replica {
  let r = holds(loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
  }, "c1"));
  r = attaching(r);
  return ok(applyResume(r, frame(1, L1, []))).replica;
}

function frame(version: number, epoch: string, updates: UpdateJson[]): UpdatesFrame {
  return { type: "updates", version, epoch, updates };
}

function attaching(r: Replica): Replica {
  return ok(noteHello(ok(beginAttach(r)).replica, ["lineage"])).replica;
}

function answer(r: Replica, doc: string, version: number, epoch: string, reset: ResetReason, landed: Landed): Step<ResetOutcome> {
  return ok(applyReset(attaching(r), { type: "snapshot", doc, version, epoch, reset, landed }));
}

function edit(r: Replica, spec: ChangeSpec) {
  return ok(applyLocalTransaction(r, ChangeSet.of(spec, r.state.doc.length)));
}

function typeText(r: Replica, text: string) {
  return ok(applyLocalTransaction(r, lineChange(replicaText(r), text)));
}

function peer(len: number, spec: ChangeSpec): UpdateJson {
  return { clientID: "p", changes: ChangeSet.of(spec, len).toJSON() };
}

/// Asking on `lineage`: S `a`, T `aX`, theirs `b` at (L2, 4).
function asking(): Replica {
  const r = edit(live("a"), { from: 1, insert: "X" }).replica;
  const res = answer(r, "b", 4, L2, "lineage", 0);
  expect(res.replica.question?.why).toBe("lineage");
  return res.replica;
}

describe("entering a question", () => {
  it("keeps T over a plain state, retires the queue's numbers and keeps the watermarks", () => {
    let r = typeText(live("a\nb"), "a\nB").replica;
    r = ok(buildPushBatch(r)).replica;
    r = typeText(r, "a\nB\nc").replica;
    const res = answer(r, "x\nb", 4, L2, "lineage", 0);
    expect(res.outcome).toBe("asked");
    expect(res.viewChange).toBeNull();
    const q = res.replica;
    expect([q.base, q.synced]).toEqual([null, null]);
    expect(queueOf(q)).toEqual([]);
    expect(replicaText(q)).toBe("a\nB\nc");
    expect(q.nextSeq).toBe(3);
    expect(q.held.get("c1")).toEqual({ minted: 2, sentUpTo: 1, landedUpTo: 0, landedEpoch: null, inherited: false });
    expect(q.question?.base?.toString()).toBe("a\nb");
    expect(q.question?.theirs).toMatchObject({ epoch: L2, version: 4 });
    expect(serializeForRecovery(q)).toMatchObject({ synced: null, queue: [], text: "a\nB\nc", base: null });
    const mine = ok(resolveQuestion(q, "mine"));
    expect(queueOf(mine.replica).map((u) => [u.client, u.seq])).toEqual([["c1", 3]]);
  });
});

describe("local edits while asking", () => {
  it("are taken unnumbered", () => {
    const r = asking();
    const res = edit(r, { from: 2, insert: "Y" });
    expect(res.outcome).toBe("plain");
    expect(replicaText(res.replica)).toBe("aXY");
    expect(res.replica.nextSeq).toBe(r.nextSeq);
    expect(res.replica.question).toBe(r.question);
    expect(res.replica.revision).toBe(r.revision + 1);
  });

  it("withdraw the question once T equals theirs", () => {
    const res = typeText(asking(), "b");
    expect(res.outcome).toBe("withdrawn");
    expect(res.replica.question).toBeNull();
    expect(res.replica.base).toEqual({ epoch: L2, version: 4 });
    expect(res.replica.synced?.toString()).toBe("b");
    expect(queueOf(res.replica)).toEqual([]);
    expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: 0, landedEpoch: L2 });
    expect(res.replica.nextSeq).toBe(2);
  });
});

describe("refreshes while asking", () => {
  it("advance only theirs and leave the view alone", () => {
    const r = asking();
    const res = ok(receiveUpdates(r, frame(4, L2, [peer(1, { from: 1, insert: "c" })])));
    expect(res.outcome).toBe("refreshed");
    expect(res.viewChange).toBeNull();
    expect(replicaText(res.replica)).toBe("aX");
    expect(res.replica.question?.theirs).toMatchObject({ epoch: L2, version: 5 });
    expect(res.replica.question?.theirs.text.toString()).toBe("bc");
    expect(ok(beginAttach(res.replica)).query).toEqual({ client: "c1", epoch: L2, version: 5, base_sha256: sha256Hex("bc") });
  });

  it("withdraw when a peer brings theirs to T", () => {
    const res = ok(receiveUpdates(asking(), frame(4, L2, [peer(1, { from: 0, to: 1, insert: "aX" })])));
    expect(res.outcome).toBe("withdrawn");
    expect(res.viewChange).toBeNull();
    expect(res.replica.question).toBeNull();
    expect(res.replica.base).toEqual({ epoch: L2, version: 5 });
  });

  it("mark an own entry or a misfit peer as a mismatch while asking", () => {
    const r = asking();
    const own = { clientID: "c1", changes: [1, [0, "X"]], seq: 1 };
    for (const entry of [own, peer(4, { from: 0, insert: "z" })]) {
      const res = ok(receiveUpdates(r, frame(4, L2, [entry])));
      expect(res.outcome).toBe("mismatch");
      expect(res.replica.question).toMatchObject({ unknownOutcome: true, theirs: { version: 4 } });
      expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([true, false]);
      expect(replicaText(res.replica)).toBe("aX");
    }
  });
});

describe("Keep mine", () => {
  /// A question over S `A\nx\nb` with T `A\nx\nB`, then a refresh to
  /// `a\nx\nb`: the server's own change to the first line.
  function refreshed(reset: ResetReason): Replica {
    const r = typeText(live("A\nx\nb"), "A\nx\nB").replica;
    const q = answer(r, "A\nx\nb\nc", 3, L2, "lineage", 0).replica;
    return reset === "lost"
      ? answer(q, "a\nx\nb", 0, L3, "lost", "unknown").replica
      : answer(q, "a\nx\nb", 4, L2, "gap", 0).replica;
  }

  it("does not take a change the server made after a rewind once lost clears the base", () => {
    const lost = refreshed("lost");
    expect(lost.question?.base).toBeNull();
    const res = ok(resolveQuestion(lost, "mine"));
    expect(res.outcome).toBe("push");
    expect(replicaText(res.replica)).toBe("A\nx\nB");
    expect(res.replica.base).toEqual({ epoch: L3, version: 0 });

    const kept = ok(resolveQuestion(refreshed("gap"), "mine"));
    expect(replicaText(kept.replica)).toBe("a\nx\nB");
  });

  it("keeps theirs-only clusters and takes mine where the two conflict", () => {
    const r = typeText(live("a\nb\nc\nd\ne"), "A\nb\nC\nd\ne").replica;
    const q = answer(r, "a2\nb\nc\nd\nE", 3, L1, "gap", 0);
    expect(q.replica.question?.why).toBe("conflict");
    const res = ok(resolveQuestion(q.replica, "mine"));
    expect(res.outcome).toBe("push");
    expect(res.notChosen).toBe("a2\nb\nc\nd\nE");
    expect(replicaText(res.replica)).toBe("A\nb\nC\nd\nE");
    expect(res.viewChange?.apply(q.replica.state.doc).toString()).toBe("A\nb\nC\nd\nE");
    expect(res.replica.synced?.toString()).toBe("a2\nb\nc\nd\nE");
    expect(ok(buildPushBatch(res.replica)).batch).toMatchObject({ version: 3, epoch: L1, updates: [{ clientID: "c1", seq: 2 }] });
  });

  it("adopts theirs when every edit already landed, doubling nothing", () => {
    let r = typeText(live("a\nb\nc"), "aX\nb\nc").replica;
    r = ok(buildPushBatch(r)).replica;
    const q = answer(r, "aX\nb\nC", 3, L1, "gap", "unknown");
    expect(q.replica.question?.why).toBe("unknown-outcome");
    const res = ok(resolveQuestion(q.replica, "mine"));
    expect(res.outcome).toBe("adopted");
    expect(replicaText(res.replica)).toBe("aX\nb\nC");
    expect(queueOf(res.replica)).toEqual([]);
    expect(res.notChosen).toBe("aX\nb\nC");
  });

  it("keeps T without a base and pushes under the fresh id", () => {
    let r = holds(restoreFromRecovery({
      format: 2, clientId: "old", nextSeq: 6,
      held: { old: { minted: 5, sentUpTo: 5, landedUpTo: 5, landedEpoch: L1 } },
      base: null, synced: null, token: "100", queue: [], text: "aX\nb\nc", pendingReset: false, poisoned: false, question: null,
    }, "c2"));
    r = answer(r, "aX\nb\nC", 3, L1, "first", 5).replica;
    expect(r.question).toMatchObject({ why: "no-base", base: null });
    const res = ok(resolveQuestion(r, "mine"));
    expect(res.outcome).toBe("push");
    expect(replicaText(res.replica)).toBe("aX\nb\nc");
    expect(ok(buildPushBatch(res.replica)).batch).toMatchObject({ version: 3, epoch: L1, updates: [{ clientID: "c2", seq: 1 }] });
  });
});

describe("Use the current text", () => {
  it("adopts theirs and hands back T", () => {
    const r = asking();
    const res = ok(resolveQuestion(r, "theirs"));
    expect(res.outcome).toBe("adopted");
    expect(res.notChosen).toBe("aX");
    expect(replicaText(res.replica)).toBe("b");
    expect(res.viewChange?.apply(r.state.doc).toString()).toBe("b");
    expect(res.replica.base).toEqual({ epoch: L2, version: 4 });
    expect(res.replica.question).toBeNull();
  });

  it("has nothing to resolve without a question", () => {
    const r = live("a");
    expect(ok(resolveQuestion(r, "theirs"))).toMatchObject({ outcome: "ignored", notChosen: null, replica: r });
  });
});
