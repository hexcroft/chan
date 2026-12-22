import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  actingIds,
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  blocksPublication,
  buildPushBatch,
  distrust,
  lineageOf,
  loadReplica,
  markRetirementSpent,
  markSpent,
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
  unprovedRetirements,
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

/// The sync route's bounds: the whole request, envelope included, through 64 MiB.
const SYNC: PushBounds = {
  maxEditableBytes: CAP, target: 64 * MiB, ceiling: 64 * MiB,
  wrap: (push) => JSON.stringify({ path: "n.md", w: "main", client: "c1", epoch: L1, version: 1, flush: true, push }),
};

/// A paste the budget cannot hold over any text.
const PASTE = "p".repeat(CAP);

/// T is S with the queue and then any held input applied; a replica with no S holds no queue; the allocator's next number is one past its last.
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

/// `r` with `next - 1` numbers given out under its allocator, every one landed in L1.
function numbered(r: Replica, next: number): Replica {
  const held = new Map(r.held);
  held.set(r.clientId, { minted: next - 1, sentUpTo: next - 1, landedUpTo: next - 1, landedEpoch: L1, inherited: false });
  return holds({ ...r, nextSeq: next, held });
}

function frame(version: number, epoch: string, updates: UpdateJson[]): UpdatesFrame {
  return { type: "updates", version, epoch, updates };
}

function snap(doc: string, version: number, epoch: string, reset: ResetReason, landed: Landed): SnapshotFrame {
  return { type: "snapshot", path: "n.md", doc, version, epoch, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset, landed };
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
  /// S `a\nb`; c1/1 types `x`; c1/2 pastes past the budget; c1/3 undoes the paste: T `a\nbx`.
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

  it("records the replaced run's retirement as proved, since the step goes in only once its record is", () => {
    const below = planOversizeRepair(confirm(pasteUndone()), CAP);
    if (below.kind !== "replace") throw new Error(`planned ${below.kind}`);
    const r = ok(below.step).replica;
    expect(r.retired).toEqual(new Map([["c1", 3]]));
    expect(unprovedRetirements(r)).toEqual([]);
    expect(lineageOf(r)).toEqual([{ id: "c1", upTo: 4 }]);
    expect(ok(markRetirementSpent(r, below.spent)).outcome).toBe("ignored");

    let last = attached(numbered(loaded("a\nb"), MAX_SEQ - 2));
    last = edit(last, { from: 3, insert: PASTE });
    last = edit(last, { from: 3, to: 3 + PASTE.length });
    const atMax = planOversizeRepair(last, CAP, "c2");
    if (atMax.kind !== "replace") throw new Error(`planned ${atMax.kind}`);
    const next = ok(atMax.step).replica;
    expect(unprovedRetirements(next)).toEqual([]);
    expect(lineageOf(next)).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }, { id: "c2", upTo: 1 }]);
    expect([...actingIds(next)]).toEqual(["c2"]);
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

  /// S `a`; c1/1 pastes 1.5 MiB and c1/2 undoes it, both pushed while they fit; a peer then appends 1 MiB to S, which puts c1/1's text, rebased, over the budget: T `a` + 1 MiB.
  function rebasedOver(): Replica {
    let r = edit(attached(loaded("a")), { from: 1, insert: HALF });
    r = edit(r, { from: 1, to: 1 + HALF.length });
    r = ok(buildPushBatch(r, SOCKET)).replica;
    expect(r.held.get("c1")?.sentUpTo).toBe(2);
    return ok(receiveUpdates(r, frame(1, L1, [{ clientID: "p", changes: [1, [0, PEER]] }]))).replica;
  }

  /// The same paste sent alone; after the peer, c1/2 replaces it with `!`, unsent: T `a` + 1 MiB + `!`.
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

    it("a proved distrust of a sent run recovers through the snapshot, which retires the run it drops", () => {
      const r = undoneAfter();
      const plan = planOversizeRepair(r, CAP);
      expect(plan).toEqual({ kind: "distrust", spent: { id: "c1", upTo: 2 } });
      if (plan.kind !== "distrust") return;
      const d = distrusted(ok(markSpent(r, plan.spent)).replica);
      expect(ok(beginAttach(d)).query.snapshot).toBe(1);

      // T equal to N settles silently, the dropped run retired.
      const same = answer(d, snap(`${S}!`, 3, L1, "gap", "unknown"));
      expect(same.outcome).toBe("adopted");
      expect(same.replica.retired).toEqual(new Map([["c1", 2]]));

      // Another text asks and retires the run; Keep mine numbers past the spent record, and marking the retirement spent leaves nothing unproved. The batch the engine builds is the same either way: holding it back until that proof is the pump's.
      const asked = answer(d, snap(S, 2, L1, "gap", 0));
      expect(asked.outcome).toBe("asked");
      expect(asked.replica.retired).toEqual(new Map([["c1", 2]]));
      expect(unprovedRetirements(asked.replica)).toEqual([{ id: "c1", upTo: 2 }]);
      const kept = ok(resolveQuestion(asked.replica, "mine")).replica;
      expect(seqs(kept)).toEqual([["c1", 3]]);
      expect(lineageOf(kept)).toEqual([{ id: "c1", upTo: 3 }]);
      const proved = ok(markRetirementSpent(kept, plan.spent)).replica;
      expect(unprovedRetirements(proved)).toEqual([]);
      expect(ok(buildPushBatch(proved, SOCKET)).batch?.updates.map((u) => u.seq)).toEqual([3]);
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
      const malformed = ok(applyReset(attaching(d), { type: "snapshot", path: "n.md", doc: S, version: 3, epoch: L1, dirty: false, conflicted: false, mtime_ns: null, cursors: [] } as SnapshotFrame));
      expect(malformed.outcome).toBe("resync");
      expect([...malformed.replica.distrusted]).toEqual(["c1"]);
      const unasked = ok(applyReset(d, snap(S, 3, L1, "gap", 2)));
      expect(unasked.outcome).toBe("resync");
      expect(unasked.replica).toBe(d);
    });
  });
});

describe("a run under a proved spent bound", () => {
  /// A budget of three bytes, on both transports.
  const BUDGET = 3;
  const TIGHT: readonly PushBounds[] = [{ ...SOCKET, maxEditableBytes: BUDGET }, { ...SYNC, maxEditableBytes: BUDGET }];

  function pushedSeqs(out: { batch: { updates: { seq: number }[] } | null }): number[] {
    return out.batch?.updates.map((u) => u.seq) ?? [];
  }

  it("starts empty on a load and on a restore", () => {
    const r = edit(attached(loaded("a")), { from: 1, insert: "b" });
    expect(r.spent).toEqual(new Map());
    expect(holds(restoreFromRecovery(serializeForRecovery(r), "c2")).spent).toEqual(new Map());
  });

  it("goes on neither transport whatever its size, and its replacement is planned", () => {
    // S `a`; c1/1 types `bb` and c1/2 types `c`: every text fits the budget.
    let r = edit(attached(loaded("a")), { from: 1, insert: "bb" });
    r = edit(r, { from: 3, insert: "c" });
    for (const upTo of [1, 2]) {
      const bound: Replica = { ...r, spent: new Map([["c1", upTo]]) };
      for (const bounds of [SOCKET, SYNC]) {
        const out = ok(buildPushBatch(bound, bounds));
        expect(out, `${upTo}`).toMatchObject({ outcome: "spent", batch: null, blocking: { client: "c1", seq: 1 } });
        expect(out.replica).toBe(bound);
      }
      const plan = planOversizeRepair(bound, CAP);
      expect(plan, `${upTo}`).toMatchObject({ kind: "replace", spent: { id: "c1", upTo: 2 } });
      if (plan.kind !== "replace") return;
      const next = ok(plan.step).replica;
      expect(seqs(next)).toEqual([["c1", 3]]);
      expect(replicaText(next)).toBe("abbc");
      expect(next.spent.size).toBe(0);
      expect(pushedSeqs(ok(buildPushBatch(next, SOCKET)))).toEqual([3]);
    }
  });

  it("stays off the wire once marked, even after a peer's rebase brings every text under the budget, and is still replaced", () => {
    // S `a`; c1/1 types `bbb`, a text over the budget, and c1/2 shortens it: T `abb` fits.
    let r = edit(attached(loaded("a")), { from: 1, insert: "bbb" });
    r = edit(r, { from: 3, to: 4 });
    expect(replicaText(r)).toBe("abb");
    for (const bounds of TIGHT) {
      expect(ok(buildPushBatch(r, bounds))).toMatchObject({ outcome: "too-large-text", blocking: { client: "c1", seq: 1 } });
    }
    const first = planOversizeRepair(r, BUDGET);
    expect(first).toMatchObject({ kind: "replace", spent: { id: "c1", upTo: 2 } });
    if (first.kind !== "replace") return;
    // Planning records nothing: only a proved record, marked, fences the run.
    expect(r.spent).toEqual(new Map());

    // The record is proved; storing T fails, so the replacement is not applied.
    const marked = ok(markSpent(r, first.spent));
    expect(marked.outcome).toBe("marked");
    expect(marked.replica.spent).toEqual(new Map([["c1", 2]]));
    expect(marked.replica.revision).toBe(r.revision + 1);

    // A peer deletes S's `a`: c1/1 now leaves `bbb`, which fits.
    const rebased = ok(receiveUpdates(marked.replica, frame(1, L1, [{ clientID: "p", changes: [[1]] }]))).replica;
    expect(replicaText(rebased)).toBe("bb");
    expect(rebased.spent).toEqual(new Map([["c1", 2]]));
    // Without the bound the run would go whole.
    expect(pushedSeqs(ok(buildPushBatch({ ...rebased, spent: new Map() }, TIGHT[0])))).toEqual([1, 2]);
    for (const bounds of TIGHT) {
      const out = ok(buildPushBatch(rebased, bounds));
      expect(out).toMatchObject({ outcome: "spent", batch: null, blocking: { client: "c1", seq: 1 } });
      expect(out.replica.held.get("c1")?.sentUpTo).toBe(0);
    }

    const plan = planOversizeRepair(rebased, BUDGET);
    expect(plan).toMatchObject({ kind: "replace", spent: { id: "c1", upTo: 2 } });
    if (plan.kind !== "replace") return;
    const next = ok(plan.step).replica;
    expect(seqs(next)).toEqual([["c1", 3]]);
    expect(replicaText(next)).toBe("bb");
    expect(next.spent.size).toBe(0);
    for (const bounds of TIGHT) expect(pushedSeqs(ok(buildPushBatch(next, bounds)))).toEqual([3]);
  });

  it("is marked only over a queued run and no lower than before, and leaves with the run", () => {
    // S `a`; c1/1 types `b` and c1/2 types `c`, both pushed.
    let r = edit(attached(loaded("a")), { from: 1, insert: "b" });
    r = ok(buildPushBatch(edit(r, { from: 2, insert: "c" }), SOCKET)).replica;
    expect(r.held.get("c1")?.sentUpTo).toBe(2);
    for (const spent of [{ id: "c1", upTo: 0 }, { id: "c9", upTo: 5 }, { id: "c1", upTo: -1 }, { id: "c1", upTo: 1.5 }]) {
      const res = ok(markSpent(r, spent));
      expect(res.outcome, JSON.stringify(spent)).toBe("ignored");
      expect(res.replica).toBe(r);
    }
    const one = ok(markSpent(r, { id: "c1", upTo: 1 })).replica;
    expect(one.spent).toEqual(new Map([["c1", 1]]));
    expect(ok(markSpent(one, { id: "c1", upTo: 1 })).replica).toBe(one);
    const two = ok(markSpent(one, { id: "c1", upTo: 2 })).replica;
    expect(two.spent).toEqual(new Map([["c1", 2]]));
    expect(ok(markSpent(two, { id: "c1", upTo: 1 })).replica).toBe(two);

    // The echo of c1/1 leaves nothing under a bound of 1, and the echo of both nothing under 2.
    const echoes = queueOf(two).map(echo);
    expect(ok(receiveUpdates(one, frame(1, L1, echoes.slice(0, 1)))).replica.spent.size).toBe(0);
    const partly = ok(receiveUpdates(two, frame(1, L1, echoes.slice(0, 1)))).replica;
    expect(partly.spent).toEqual(new Map([["c1", 2]]));
    expect(ok(receiveUpdates(partly, frame(2, L1, echoes.slice(1)))).replica.spent.size).toBe(0);

    // So does a reset whose receipt settles the run, and one that asks.
    const settled = answer(two, snap("abc", 3, L1, "gap", 2));
    expect([settled.outcome, settled.replica.spent.size]).toEqual(["adopted", 0]);
    const asked = answer(two, snap("z", 0, L1, "lost", "unknown"));
    expect([asked.outcome, asked.replica.spent.size]).toEqual(["asked", 0]);
  });
});
