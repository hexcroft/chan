import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  blocksPublication,
  buildPushBatch,
  distrust,
  loadReplica,
  MAX_SEQ,
  noteHello,
  planOversizeRepair,
  queueOf,
  receiveUpdates,
  replicaDoc,
  replicaText,
  resolveQuestion,
  restoreFromRecovery,
  serializeForRecovery,
  stopReplica,
  type PushBounds,
  type QueuedUpdate,
  type Replica,
  type ResetOutcome,
  type Step,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import { sha256Hex } from "./sha256";
import type { Landed, ResetReason, SnapshotFrame, UpdateJson, UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const MiB = 1024 * 1024;
const CAP = 2097152;

/// The socket's bounds over the server's text budget.
const SOCKET: PushBounds = { maxEditableBytes: CAP, target: 8 * MiB, ceiling: 16 * MiB - 1, wrap: (p) => JSON.stringify(p) };

/// A paste the budget cannot hold over any text.
const PASTE = "p".repeat(CAP);

/// T is S with the queue and then any held input applied; a replica with
/// no S holds no queue; the allocator's next number is one past its last.
function holds(r: Replica): Replica {
  const queue = queueOf(r);
  expect(r.nextSeq).toBe(r.held.get(r.clientId)!.minted + 1);
  if (r.synced === null) {
    expect(queue).toEqual([]);
    return r;
  }
  let t: Text = r.synced;
  for (const u of queue) t = u.changes.apply(t);
  if (r.heldInput !== null) t = r.heldInput.apply(t);
  expect(t.length).toBe(replicaDoc(r).length);
  expect(t.eq(replicaDoc(r))).toBe(true);
  return r;
}

function ok<S extends { replica: Replica }>(step: S): S {
  holds(step.replica);
  return step;
}

function loaded(content: string, id = "c1"): Replica {
  return holds(loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: CAP,
  }, id));
}

/// `r` with `next - 1` numbers given out under its allocator, every one
/// landed in L1.
function numbered(r: Replica, next: number): Replica {
  const held = new Map(r.held);
  held.set(r.clientId, { minted: next - 1, sentUpTo: next - 1, landedUpTo: next - 1, landedEpoch: L1, inherited: false });
  return holds({ ...r, nextSeq: next, held });
}

function frame(version: number, epoch: string, updates: UpdateJson[]): UpdatesFrame {
  return { type: "updates", version, epoch, updates };
}

function snap(doc: string, version: number, epoch: string, reset: ResetReason, landed: Landed): SnapshotFrame {
  return { type: "snapshot", doc, version, epoch, reset, landed };
}

function attaching(r: Replica): Replica {
  return ok(noteHello(ok(beginAttach(r)).replica, ["lineage"])).replica;
}

function attached(r: Replica): Replica {
  const s = attaching(r);
  return ok(applyResume(s, frame(s.base!.version, s.base!.epoch, []))).replica;
}

function local(r: Replica, spec: ChangeSpec): Step<string> {
  return ok(applyLocalTransaction(r, ChangeSet.of(spec, replicaDoc(r).length)));
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return local(r, spec).replica;
}

function echo(u: QueuedUpdate): UpdateJson {
  return { clientID: u.client, changes: u.changes.toJSON(), seq: u.seq };
}

/// Pushes the head run under `bounds` and takes the echo of what went.
function confirm(r: Replica, bounds: PushBounds = SOCKET): Replica {
  const sent = ok(buildPushBatch(r, bounds));
  expect(sent.outcome).toBe("sent");
  const echoes = queueOf(sent.replica).slice(0, sent.batch!.updates.length).map(echo);
  return ok(receiveUpdates(sent.replica, frame(sent.replica.base!.version, L1, echoes))).replica;
}

function seqs(r: Replica): [string, number][] {
  return queueOf(r).map((u) => [u.client, u.seq]);
}

function answer(r: Replica, f: SnapshotFrame): Step<ResetOutcome> {
  return ok(applyReset(attaching(r), f));
}

describe("an unsent run over the budget", () => {
  /// S `a\nb`; c1/1 types `x`; c1/2 pastes past the budget; c1/3 undoes
  /// the paste: T `a\nbx`.
  function pasteUndone(): Replica {
    let r = edit(attached(loaded("a\nb")), { from: 3, insert: "x" });
    r = edit(r, { from: 4, insert: PASTE });
    return edit(r, { from: 4, to: 4 + PASTE.length });
  }

  it("waits while an earlier update of the allocator's is queued, which pushes alone", () => {
    const r = pasteUndone();
    expect(planOversizeRepair(r, CAP)).toEqual({ kind: "wait" });
    const sent = ok(buildPushBatch(r, SOCKET));
    expect(sent.outcome).toBe("sent");
    expect(sent.batch?.updates.map((u) => u.seq)).toEqual([1]);
    // Sent and not yet confirmed, it still comes first.
    expect(planOversizeRepair(sent.replica, CAP)).toEqual({ kind: "wait" });
  });

  it("is then replaced by one built update at the old next number, kept even when empty", () => {
    const r = confirm(pasteUndone());
    expect(seqs(r)).toEqual([["c1", 2], ["c1", 3]]);
    expect(ok(buildPushBatch(r, SOCKET))).toMatchObject({ outcome: "too-large-text", blocking: { client: "c1", seq: 2 } });

    const plan = planOversizeRepair(r, CAP);
    expect(plan.kind).toBe("replace");
    if (plan.kind !== "replace") return;
    expect(plan.spent).toEqual({ id: "c1", upTo: 3 });
    const step = ok(plan.step);
    expect(step.outcome).toBe("replaced");
    expect(step.viewChange).toBeNull();
    const next = step.replica;
    expect(seqs(next)).toEqual([["c1", 4]]);
    expect(queueOf(next)[0].built).toBe(true);
    expect(queueOf(next)[0].changes.empty).toBe(true);
    expect(replicaText(next)).toBe("a\nbx");
    expect(next.nextSeq).toBe(5);
    expect(next.held.get("c1")).toMatchObject({ minted: 4, sentUpTo: 1, landedUpTo: 1 });
    expect([...next.retired]).toEqual([["c1", 3]]);
    expect(next.revision).toBe(r.revision + 1);
    // The replica the plan was made from is unchanged.
    expect(seqs(r)).toEqual([["c1", 2], ["c1", 3]]);
    expect(r.retired.size).toBe(0);

    const pushed = ok(buildPushBatch(next, SOCKET));
    expect(pushed.batch?.updates).toEqual([{ clientID: "c1", changes: [4], seq: 4 }]);
    const settled = confirm(next);
    expect(queueOf(settled)).toEqual([]);
    expect(settled.held.get("c1")).toMatchObject({ landedUpTo: 4, sentUpTo: 4 });
    expect(planOversizeRepair(settled, CAP)).toEqual({ kind: "none" });
  });

  it("builds the update from the text before the run to T", () => {
    let r = edit(attached(loaded("a\nb")), { from: 3, insert: PASTE });
    r = edit(r, { from: 3, to: 3 + PASTE.length, insert: "\ny" });
    const plan = planOversizeRepair(r, CAP);
    expect(plan.kind).toBe("replace");
    if (plan.kind !== "replace") return;
    expect(plan.spent).toEqual({ id: "c1", upTo: 2 });
    const next = ok(plan.step).replica;
    expect(seqs(next)).toEqual([["c1", 3]]);
    const u = queueOf(next)[0];
    expect(u.built).toBe(true);
    expect(u.changes.apply(next.synced!).toString()).toBe("a\nb\ny");
    expect(next.held.get("c1")).toMatchObject({ minted: 3, sentUpTo: 0 });
    expect([...next.retired]).toEqual([["c1", 2]]);
  });

  it("builds the update over an inherited run queued before it", () => {
    const lost = edit(attached(loaded("a\nb")), { from: 0, insert: "x" });
    let r = attached(holds(restoreFromRecovery(serializeForRecovery(lost), "c2")));
    r = edit(r, { from: 4, insert: PASTE });
    r = edit(r, { from: 4, to: 4 + PASTE.length, insert: "\nz" });
    expect(seqs(r)).toEqual([["c1", 1], ["c2", 1], ["c2", 2]]);
    const plan = planOversizeRepair(r, CAP);
    if (plan.kind !== "replace") throw new Error(`planned ${plan.kind}`);
    expect(plan.spent).toEqual({ id: "c2", upTo: 2 });
    const next = ok(plan.step).replica;
    expect(seqs(next)).toEqual([["c1", 1], ["c2", 3]]);
    expect(replicaText(next)).toBe("xa\nb\nz");
    expect(queueOf(next)[1].changes.apply(Text.of(["xa", "b"])).toString()).toBe("xa\nb\nz");
  });

  it("is left alone while T itself is over, and nothing is planned without an over-budget text", () => {
    const over = edit(attached(loaded("a\nb")), { from: 3, insert: PASTE });
    expect(planOversizeRepair(over, CAP)).toEqual({ kind: "none" });
    const small = edit(edit(attached(loaded("a\nb")), { from: 3, insert: "x" }), { from: 0, to: 1 });
    expect(planOversizeRepair(small, CAP)).toEqual({ kind: "none" });
    expect(planOversizeRepair(attached(loaded("a\nb")), CAP)).toEqual({ kind: "none" });
    // At exactly the budget the text fits.
    const full = edit(edit(attached(loaded("ab")), { from: 2, insert: "p".repeat(CAP - 2) }), { from: 0, to: 1 });
    expect(planOversizeRepair(full, CAP)).toEqual({ kind: "none" });
    const past = edit(edit(attached(loaded("ab")), { from: 2, insert: "p".repeat(CAP - 1) }), { from: 0, to: 1 });
    expect(planOversizeRepair(past, CAP).kind).toBe("replace");
  });

  it("asks for a fresh allocator at MAX, and numbers the update 1 under it", () => {
    let r = attached(numbered(loaded("a\nb"), MAX_SEQ - 2));
    r = edit(r, { from: 3, insert: PASTE });
    r = edit(r, { from: 3, to: 3 + PASTE.length });
    expect(seqs(r)).toEqual([["c1", MAX_SEQ - 2], ["c1", MAX_SEQ - 1]]);
    expect(r.nextSeq).toBe(MAX_SEQ);
    expect(planOversizeRepair(r, CAP)).toEqual({ kind: "rekey" });
    expect(planOversizeRepair(r, CAP, "c1")).toEqual({ kind: "rekey" });

    const plan = planOversizeRepair(r, CAP, "c2");
    expect(plan.kind).toBe("replace");
    if (plan.kind !== "replace") return;
    expect(plan.spent).toEqual({ id: "c1", upTo: MAX_SEQ - 1 });
    const next = ok(plan.step).replica;
    expect(next.clientId).toBe("c2");
    expect(seqs(next)).toEqual([["c2", 1]]);
    expect(queueOf(next)[0].built).toBe(true);
    expect(next.nextSeq).toBe(2);
    expect(next.held.get("c1")).toMatchObject({ minted: MAX_SEQ - 1, inherited: false });
    expect(next.held.get("c2")).toMatchObject({ minted: 1, sentUpTo: 0 });
    expect([...next.retired]).toEqual([["c1", MAX_SEQ - 1]]);
    expect([next.attachingClient, next.attachedClient]).toEqual([null, null]);
    expect(replicaText(next)).toBe("a\nb");
  });

  it("at MAX takes the held undo into the built update", () => {
    let r = attached(numbered(loaded("a\nb"), MAX_SEQ - 1));
    r = edit(r, { from: 3, insert: PASTE });
    const undo = local(r, { from: 3, to: 3 + PASTE.length, insert: "!" });
    expect(undo.outcome).toBe("held");
    expect(planOversizeRepair(undo.replica, CAP)).toEqual({ kind: "rekey" });
    const plan = planOversizeRepair(undo.replica, CAP, "c2");
    if (plan.kind !== "replace") throw new Error(`planned ${plan.kind}`);
    const next = ok(plan.step).replica;
    expect(next.heldInput).toBeNull();
    expect(seqs(next)).toEqual([["c2", 1]]);
    expect(replicaText(next)).toBe("a\nb!");
    expect(queueOf(next)[0].changes.apply(next.synced!).toString()).toBe("a\nb!");
  });
});

describe("a sent or inherited update over the budget", () => {
  const HALF = "p".repeat(1.5 * MiB);
  const PEER = "q".repeat(MiB);

  /// S `a`; c1/1 pastes 1.5 MiB and c1/2 undoes it, both pushed while they
  /// fit; a peer then appends 1 MiB to S, which puts c1/1's text, rebased,
  /// over the budget: T `a` + 1 MiB.
  function rebasedOver(): Replica {
    let r = edit(attached(loaded("a")), { from: 1, insert: HALF });
    r = edit(r, { from: 1, to: 1 + HALF.length });
    r = ok(buildPushBatch(r, SOCKET)).replica;
    expect(r.held.get("c1")?.sentUpTo).toBe(2);
    return ok(receiveUpdates(r, frame(1, L1, [{ clientID: "p", changes: [1, [0, PEER]] }]))).replica;
  }

  /// The same paste sent alone; after the peer, c1/2 replaces it with `!`,
  /// unsent: T `a` + 1 MiB + `!`.
  function undoneAfter(): Replica {
    let r = edit(attached(loaded("a")), { from: 1, insert: HALF });
    r = ok(buildPushBatch(r, SOCKET)).replica;
    r = ok(receiveUpdates(r, frame(1, L1, [{ clientID: "p", changes: [1, [0, PEER]] }]))).replica;
    return edit(r, { from: 1 + PEER.length, to: 1 + PEER.length + HALF.length, insert: "!" });
  }

  it("is distrusted through the id's highest queued number, sent or not", () => {
    for (const [r, T] of [[rebasedOver(), `a${PEER}`], [undoneAfter(), `a${PEER}!`]] as const) {
      expect(replicaText(r)).toBe(T);
      expect(planOversizeRepair(r, CAP)).toEqual({ kind: "distrust", spent: { id: "c1", upTo: 2 } });
      expect(ok(buildPushBatch(r, SOCKET))).toMatchObject({ outcome: "too-large-text", blocking: { client: "c1", seq: 1 } });
    }
  });

  it("is distrusted when inherited, though the lost page never sent it", () => {
    let lost = edit(attached(loaded("a\nb")), { from: 3, insert: PASTE });
    lost = edit(lost, { from: 3, to: 3 + PASTE.length });
    expect(lost.held.get("c1")?.sentUpTo).toBe(0);
    const r = attached(holds(restoreFromRecovery(serializeForRecovery(lost), "c2")));
    expect(planOversizeRepair(r, CAP)).toEqual({ kind: "distrust", spent: { id: "c1", upTo: 2 } });
  });

  it("distrusting blocks publication and stepping, forces a snapshot, and sets no other flag", () => {
    const r = rebasedOver();
    const res = ok(distrust(r, ["c1"]));
    expect(res.outcome).toBe("distrusted");
    expect(res.viewChange).toBeNull();
    const d = res.replica;
    expect([...d.distrusted]).toEqual(["c1"]);
    expect([d.pendingReset, d.poisoned]).toEqual([false, false]);
    expect(d.revision).toBe(r.revision + 1);
    expect(ok(distrust(d, ["c1"])).replica).toBe(d);
    expect(ok(distrust(r, [])).outcome).toBe("ignored");
    expect(ok(distrust(ok(stopReplica(r, "moved")).replica, ["c1"])).outcome).toBe("ignored");
    expect(planOversizeRepair(d, CAP)).toEqual({ kind: "none" });

    expect([blocksPublication(r), blocksPublication(d)]).toEqual([false, true]);
    expect(ok(buildPushBatch(d, OPEN_BOUNDS))).toMatchObject({ outcome: "none", batch: null });
    expect(ok(beginAttach(d)).query).toEqual({
      client: "c1", epoch: L1, version: 2, base_sha256: sha256Hex(`a${PEER}`), snapshot: 1,
    });
    const at = attaching(d);
    expect(ok(applyResume(at, frame(2, L1, []))).outcome).toBe("ignored");
    expect(ok(receiveUpdates(d, frame(2, L1, [{ clientID: "p", changes: [1 + PEER.length, [0, "!"]] }]))).outcome).toBe("ignored");
  });

  describe("at the next snapshot", () => {
    const S = `a${PEER}`;
    const distrusted = (r: Replica) => ok(distrust(r, ["c1"])).replica;

    it("a receipt that settles the run adopts N silently", () => {
      const res = answer(distrusted(rebasedOver()), snap(`${S}!`, 5, L1, "gap", 2));
      expect(res.outcome).toBe("adopted");
      expect(replicaText(res.replica)).toBe(`${S}!`);
      expect(res.replica.distrusted.size).toBe(0);
      expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: 2 });
    });

    it("T equal to N adopts it silently", () => {
      for (const [r, T] of [[rebasedOver(), S], [undoneAfter(), `${S}!`]] as const) {
        const res = answer(distrusted(r), snap(T, 3, L1, "gap", "unknown"));
        expect(res.outcome).toBe("adopted");
        expect(res.replica.distrusted.size).toBe(0);
      }
    });

    it("a run left under the distrusted id asks, and Keep mine numbers past the spent record", () => {
      // Nothing of c1's landed and N is S: trusted, the run would push again.
      const f = snap(S, 2, L1, "gap", 0);
      expect(answer(undoneAfter(), f).outcome).toBe("push");
      const res = answer(distrusted(undoneAfter()), f);
      expect(res.outcome).toBe("asked");
      expect(res.replica.question).toMatchObject({ why: "unknown-outcome", unknownOutcome: true });
      expect(res.replica.distrusted.size).toBe(0);
      expect(replicaText(res.replica)).toBe(`${S}!`);

      const kept = ok(resolveQuestion(res.replica, "mine"));
      expect(kept.outcome).toBe("push");
      expect(seqs(kept.replica)).toEqual([["c1", 3]]);
      const sent = ok(buildPushBatch(kept.replica, SOCKET));
      expect(sent.outcome).toBe("sent");
      expect(sent.batch?.updates.map((u) => u.seq)).toEqual([3]);
    });

    it("asks only for the distrusted id's own run", () => {
      // A lost page's c1/1 restored under c2, which queues c2/1.
      const lost = edit(attached(loaded("a\nb")), { from: 3, insert: "\nc" });
      let r = edit(holds(restoreFromRecovery(serializeForRecovery(lost), "c2")), { from: 0, insert: "!" });
      r = distrusted(r);
      const settled = answer(r, snap("a\nb\nc", 2, L1, "gap", 1));
      expect(settled.outcome).toBe("push");
      expect(seqs(settled.replica)).toEqual([["c2", 1]]);
      expect(settled.replica.distrusted.size).toBe(0);
      const unsettled = answer(r, snap("a\nb", 1, L1, "gap", 0));
      expect(unsettled.outcome).toBe("asked");
      expect(unsettled.replica.question?.why).toBe("unknown-outcome");
    });

    it("every other valid answer clears it; a malformed or unasked one keeps it", () => {
      const d = distrusted(rebasedOver());
      const cleared: [SnapshotFrame, ResetOutcome][] = [
        [snap("a\r\nb", 3, L1, "gap", 2), "stopped"],
        [snap("z", 0, L1, "lost", "unknown"), "asked"],
      ];
      for (const [f, outcome] of cleared) {
        const res = answer(d, f);
        expect(res.outcome).toBe(outcome);
        expect(res.replica.distrusted.size).toBe(0);
        expect(replicaText(res.replica)).toBe(S);
      }
      const malformed = ok(applyReset(attaching(d), { type: "snapshot", doc: S, version: 3, epoch: L1 } as SnapshotFrame));
      expect(malformed.outcome).toBe("resync");
      expect([...malformed.replica.distrusted]).toEqual(["c1"]);
      const unasked = ok(applyReset(d, snap(S, 3, L1, "gap", 2)));
      expect(unasked.outcome).toBe("resync");
      expect(unasked.replica).toBe(d);
    });
  });
});
