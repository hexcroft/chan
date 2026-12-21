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
  headRun,
  isReplicaEligible,
  loadReplica,
  markRecoveryStored,
  needsReattach,
  noteDetached,
  noteError,
  noteHello,
  noteServerFrame,
  noteSyncRoute404,
  queueOf,
  receiveUpdates,
  replicaText,
  requestSnapshot,
  resolveQuestion,
  restoreFromRecovery,
  serializeForRecovery,
  stopReplica,
  type QueuedUpdate,
  type Replica,
  type ReplicaLoad,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import { sha256Hex } from "./sha256";
import type {
  Landed, PushFailedFrame, PushOkFrame, PushStaleFrame, ResetReason, SnapshotFrame, UpdateJson, UpdatesFrame,
} from "./wire";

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

function baseLoad(content: string): ReplicaLoad {
  return {
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
  };
}

function loaded(content: string, base: { epoch: string; version: number } | null = { epoch: L1, version: 1 },
  mtimeNs: string | null = "100", id = "c1"): Replica {
  return holds(loadReplica({
    ...baseLoad(content), authorityEpoch: base?.epoch ?? null, authorityVersion: base?.version ?? null, mtimeNs,
  }, id));
}

function frame(version: number, epoch: string, updates: UpdateJson[]): UpdatesFrame {
  return { type: "updates", version, epoch, updates };
}

function snap(doc: string, version: number, epoch: string, reset: ResetReason, landed: Landed): SnapshotFrame {
  return { type: "snapshot", path: "n.md", doc, version, epoch, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset, landed };
}

/// Attaches and takes an empty resume at the attach's identity.
function attached(r: Replica): Replica {
  let s = ok(beginAttach(r)).replica;
  s = ok(noteHello(s, ["lineage"])).replica;
  const at = s.question !== null ? s.question.theirs : s.base!;
  return ok(applyResume(s, frame(at.version, at.epoch, []))).replica;
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return ok(applyLocalTransaction(r, ChangeSet.of(spec, r.state.doc.length))).replica;
}

function peer(len: number, spec: ChangeSpec, id = "p"): UpdateJson {
  return { clientID: id, changes: ChangeSet.of(spec, len).toJSON() };
}

/// A peer entry appending a line that holds a carriage return. Built as JSON:
/// `ChangeSet.of` would split the insert at the CR.
function crPeer(len: number): UpdateJson {
  return { clientID: "p", changes: [len, [0, "x\r"]] };
}

function echo(u: QueuedUpdate): UpdateJson {
  return { clientID: u.client, changes: u.changes.toJSON(), seq: u.seq };
}

function push(r: Replica): Replica {
  const sent = ok(buildPushBatch(r, OPEN_BOUNDS));
  expect(sent.batch).not.toBeNull();
  return sent.replica;
}

/// A replica asking on `lineage`: S `a`, T `aX`, theirs `b` at (L2, 4).
function asking(): Replica {
  let r = edit(attached(loaded("a")), { from: 1, insert: "X" });
  r = ok(beginAttach(r)).replica;
  const reset = ok(applyReset(r, snap("b", 4, L2, "lineage", 0)));
  expect(reset.outcome).toBe("asked");
  return reset.replica;
}

describe("identity and numbering", () => {
  it("names a lineage only when the load names its epoch", () => {
    const named = loaded("abc", { epoch: L1, version: 7 });
    expect(named.base).toEqual({ epoch: L1, version: 7 });
    expect(named.synced?.toString()).toBe("abc");
    expect(named.token).toBe("100");

    const unnamed = holds(loadReplica({ ...baseLoad("abc"), authorityEpoch: null, authorityVersion: 3 }, "c1"));
    expect(unnamed.base).toBeNull();
    expect(unnamed.synced?.toString()).toBe("abc");
    expect([...unnamed.held]).toEqual([["c1", { minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: null, inherited: false }]]);
    expect(unnamed.nextSeq).toBe(1);
  });

  it("numbers new edits under the allocator from 1 and never reuses a number", () => {
    let r = attached(loaded("abc"));
    expect(ok(applyLocalTransaction(r, ChangeSet.empty(3))).outcome).toBe("none");
    const first = ok(applyLocalTransaction(r, ChangeSet.of({ from: 3, insert: "d" }, 3)));
    expect(first.outcome).toBe("queued");
    expect(first.viewChange).toBeNull();
    r = edit(first.replica, { from: 4, insert: "e" });
    expect(queueOf(r).map((u) => [u.client, u.seq])).toEqual([["c1", 1], ["c1", 2]]);
    expect(r.held.get("c1")?.minted).toBe(2);
    r = push(r);
    const queue = queueOf(r);
    r = ok(receiveUpdates(r, frame(1, L1, queue.map(echo)))).replica;
    expect(queueOf(r)).toEqual([]);
    r = edit(r, { from: 0, insert: "z" });
    expect(queueOf(r).map((u) => u.seq)).toEqual([3]);
    expect(r.nextSeq).toBe(4);
  });

  it("judges eligibility by window, draft, kind, carriage returns and the byte budget", () => {
    expect(isReplicaEligible(baseLoad("abc"))).toBe(true);
    expect(isReplicaEligible({ ...baseLoad("abc"), workspaceWindow: false })).toBe(false);
    expect(isReplicaEligible({ ...baseLoad("abc"), draft: true })).toBe(false);
    expect(isReplicaEligible({ ...baseLoad("abc"), editableText: false })).toBe(false);
    expect(isReplicaEligible(baseLoad("a\r\nb"))).toBe(false);
    // Two bytes per U+00E9, four per astral character (two UTF-16 units).
    expect(isReplicaEligible({ ...baseLoad("\u00e9\u00e9"), maxEditableBytes: 4 })).toBe(true);
    expect(isReplicaEligible({ ...baseLoad("\u00e9\u00e9"), maxEditableBytes: 3 })).toBe(false);
    expect(isReplicaEligible({ ...baseLoad("\u{1F600}"), maxEditableBytes: 4 })).toBe(true);
    expect(isReplicaEligible({ ...baseLoad("\u{1F600}"), maxEditableBytes: 3 })).toBe(false);
    expect(isReplicaEligible({ ...baseLoad("abcd"), maxEditableBytes: 3 })).toBe(false);
  });
});

describe("push batches", () => {
  it("carries the head run with mapped-empty updates and records what it sent", () => {
    let r = attached(loaded("abcde"));
    r = edit(r, { from: 2, to: 3 });
    r = edit(r, { from: 0, insert: "Q" });
    // A peer deletes "bcd", which holds the first update's deletion.
    r = ok(receiveUpdates(r, frame(1, L1, [peer(5, { from: 1, to: 4 })]))).replica;
    expect(replicaText(r)).toBe("Qae");
    const sent = ok(buildPushBatch(r, OPEN_BOUNDS));
    expect(sent.outcome).toBe("sent");
    expect(sent.batch).toEqual({
      type: "push", version: 2, epoch: L1,
      updates: [
        { clientID: "c1", changes: [2], seq: 1 },
        { clientID: "c1", changes: [[0, "Q"], 2], seq: 2 },
      ],
    });
    expect(sent.replica.held.get("c1")?.sentUpTo).toBe(2);
    expect(sent.replica.revision).toBe(r.revision + 1);
    const landed = ok(receiveUpdates(sent.replica, frame(2, L1, queueOf(sent.replica).map(echo))));
    expect(landed.outcome).toBe("applied");
    expect(landed.replica.synced?.toString()).toBe("Qae");
    expect(landed.replica.held.get("c1")).toMatchObject({ landedUpTo: 2, landedEpoch: L1 });
  });

  it("pushes nothing without the cap, an attachment, a queue, or while a reset is pending", () => {
    let r = loaded("abc");
    r = edit(r, { from: 3, insert: "d" });
    expect(ok(buildPushBatch(r, OPEN_BOUNDS)).batch).toBeNull();
    r = ok(beginAttach(r)).replica;
    r = ok(applyResume(r, frame(1, L1, []))).replica;
    expect(r.attachedClient).toBe("c1");
    expect(ok(buildPushBatch(r, OPEN_BOUNDS)).batch).toBeNull();
    r = ok(noteHello(r, ["lineage"])).replica;
    expect(ok(buildPushBatch(r, OPEN_BOUNDS)).batch).not.toBeNull();
    const mismatched = ok(receiveUpdates(r, frame(1, L1, [{ ...echo(queueOf(r)[0]) }])));
    expect(mismatched.outcome).toBe("mismatch");
    expect(ok(buildPushBatch(mismatched.replica, OPEN_BOUNDS)).batch).toBeNull();

    const empty = attached(loaded("abc"));
    expect(ok(buildPushBatch(empty, OPEN_BOUNDS))).toMatchObject({ batch: null, outcome: "none" });
  });

  it("pushes one run per attachment and asks for the next run's attach", () => {
    const lost = edit(attached(loaded("abc")), { from: 3, insert: "X" });
    let r = holds(restoreFromRecovery(serializeForRecovery(lost), "c2"));
    r = edit(r, { from: 4, insert: "Y" });
    expect(headRun(r)?.client).toBe("c1");
    expect(needsReattach(r)).toBe(false);
    const first = ok(beginAttach(r));
    expect(first.query.client).toBe("c1");
    r = attached(r);
    const sent = ok(buildPushBatch(r, OPEN_BOUNDS));
    expect(sent.batch?.updates).toEqual([{ clientID: "c1", changes: [3, [0, "X"]], seq: 1 }]);
    r = ok(receiveUpdates(sent.replica, frame(1, L1, [echo(queueOf(r)[0])]))).replica;
    expect(headRun(r)?.client).toBe("c2");
    expect(needsReattach(r)).toBe(true);
    expect(ok(buildPushBatch(r, OPEN_BOUNDS)).batch).toBeNull();
    const second = ok(beginAttach(r));
    expect(second.query.client).toBe("c2");
    expect(second.replica.attachedClient).toBeNull();
    r = attached(r);
    expect(needsReattach(r)).toBe(false);
    expect(ok(buildPushBatch(r, OPEN_BOUNDS)).batch?.updates).toEqual([{ clientID: "c2", changes: [4, [0, "Y"]], seq: 1 }]);
  });
});

describe("attach queries", () => {
  it("names the base with the hash of S, not of T", () => {
    let r = attached(loaded("abc", { epoch: L1, version: 9 }));
    r = edit(r, { from: 0, insert: "X" });
    const { query, replica } = ok(beginAttach(r));
    expect(query).toEqual({ client: "c1", epoch: L1, version: 9, base_sha256: sha256Hex("abc") });
    expect(replica.attachingClient).toBe("c1");
    expect(replica.attachedClient).toBeNull();
    expect(replica.revision).toBe(r.revision);
  });

  it("names theirs with the hash of theirs while asking", () => {
    expect(ok(beginAttach(asking())).query).toEqual({ client: "c1", epoch: L2, version: 4, base_sha256: sha256Hex("b") });
  });

  it("names the file time only without a base, and only when it has one", () => {
    expect(ok(beginAttach(loaded("abc", null, "77"))).query).toEqual({ client: "c1", mtime_ns: "77" });
    expect(ok(beginAttach(loaded("abc", null, null))).query).toEqual({ client: "c1" });
    expect(ok(beginAttach(loaded("abc", { epoch: L1, version: 1 }, "77"))).query).not.toHaveProperty("mtime_ns");
  });

  it("adds snapshot: 1 on top of the identity while a reset is pending", () => {
    let r = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    r = ok(noteError(r, "behind-receipt")).replica;
    expect(ok(beginAttach(r)).query).toEqual({
      client: "c1", epoch: L1, version: 1, base_sha256: sha256Hex("abc"), snapshot: 1,
    });
  });
});

describe("receiving", () => {
  it("steps a frame's peers one entry at a time", () => {
    let r = edit(attached(loaded("ab")), { from: 0, insert: "X" });
    const entries = [peer(2, { from: 0, to: 1 }), peer(1, { from: 0, insert: "Y" })];
    const whole = ok(receiveUpdates(r, frame(1, L1, entries)));
    expect(whole.outcome).toBe("applied");
    // Composing the two peers first would put X before Y.
    expect(replicaText(whole.replica)).toBe("YXb");
    expect(whole.viewChange?.apply(r.state.doc).toString()).toBe("YXb");
    expect(whole.replica.synced?.toString()).toBe("Yb");
    expect(whole.replica.base).toEqual({ epoch: L1, version: 3 });
    expect(queueOf(whole.replica)[0].changes.toJSON()).toEqual([1, [0, "X"], 1]);

    let stepped = ok(receiveUpdates(r, frame(1, L1, [entries[0]]))).replica;
    stepped = ok(receiveUpdates(stepped, frame(2, L1, [entries[1]]))).replica;
    expect(replicaText(stepped)).toBe("YXb");
    expect(queueOf(stepped)[0].changes.toJSON()).toEqual(queueOf(whole.replica)[0].changes.toJSON());

    r = push(whole.replica);
    const head = queueOf(r)[0];
    const composed = ok(receiveUpdates(r, frame(3, L1, [{ clientID: "c1", changes: [[0, "X"], 2], seq: 1 }])));
    expect(composed.outcome).toBe("mismatch");
    const confirmed = ok(receiveUpdates(r, frame(3, L1, [echo(head)])));
    expect(confirmed.outcome).toBe("applied");
    expect(confirmed.viewChange).toBeNull();
    expect(confirmed.replica.synced?.toString()).toBe("YXb");
    expect(confirmed.replica.held.get("c1")).toMatchObject({ landedUpTo: 1, landedEpoch: L1 });
  });

  it("refuses an own echo that is not exactly the queue's head, committing nothing", () => {
    let r = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    r = edit(r, { from: 4, insert: "Y" });
    const unsent = r;
    r = push(r);
    const u2 = queueOf(r)[1];
    // Alone, or after a peer that appends `p`, each echo below carries the
    // head's exact form at its position, so only the field a case changes
    // can refuse it.
    for (const [before, len] of [[[], 3], [[peer(3, { from: 3, insert: "p" })], 4]] as const) {
      const head: UpdateJson = { clientID: "c1", changes: [[0, "X"], len], seq: 1 };
      const taken = ok(receiveUpdates(r, frame(1, L1, [...before, head])));
      expect(taken.outcome).toBe("applied");
      expect(taken.replica.held.get("c1")?.landedUpTo).toBe(1);
      const cases: [string, Replica, UpdateJson][] = [
        ["other changes", r, { ...head, changes: [[0, "Z"], len] }],
        ["another seq", r, { ...head, seq: 2 }],
        ["no seq", r, { clientID: "c1", changes: head.changes }],
        ["not the head", r, echo(u2)],
        ["above what was sent", unsent, head],
      ];
      for (const [name, from, entry] of cases) {
        const at = `${name}, ${len === 3 ? "alone" : "after a peer"}`;
        const res = ok(receiveUpdates(from, frame(1, L1, [...before, entry])));
        expect(res.outcome, at).toBe("mismatch");
        expect(replicaText(res.replica), at).toBe(replicaText(from));
        expect(res.replica.synced, at).toBe(from.synced);
        expect(res.replica.base, at).toEqual(from.base);
        expect(res.replica.held, at).toBe(from.held);
        expect(queueOf(res.replica), at).toEqual(queueOf(from));
        expect([res.replica.pendingReset, res.replica.poisoned], at).toEqual([true, true]);
        expect(res.viewChange, at).toBeNull();
      }
    }
  });

  it("refuses an echo under another held id that carries the head's seq and exact changes", () => {
    // A queues A/1 over `a`; its copy restores as B, which queues B/1; B's
    // copy restores as C, holding A and B, each counting 1 as sent.
    const a = edit(attached(loaded("a", { epoch: L1, version: 1 }, "100", "A")), { from: 1, insert: "X" });
    const b = edit(holds(restoreFromRecovery(serializeForRecovery(a), "B")), { from: 2, insert: "Y" });
    let c = holds(restoreFromRecovery(serializeForRecovery(b), "C"));
    expect(queueOf(c).map((u) => [u.client, u.seq])).toEqual([["A", 1], ["B", 1]]);
    expect(c.held.get("B")?.sentUpTo).toBe(1);
    c = ok(noteHello(ok(beginAttach(c)).replica, ["lineage"])).replica;
    const head = echo(queueOf(c)[0]);
    expect(ok(applyResume(c, frame(1, L1, [head]))).outcome).toBe("resumed");
    const res = ok(applyResume(c, frame(1, L1, [{ ...head, clientID: "B" }])));
    expect(res.outcome).toBe("mismatch");
    expect(replicaText(res.replica)).toBe("aXY");
    expect(res.replica.synced).toBe(c.synced);
    expect(res.replica.base).toEqual(c.base);
    expect(res.replica.held).toBe(c.held);
    expect(queueOf(res.replica)).toEqual(queueOf(c));
    expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([true, true]);
    expect([res.replica.attachingClient, res.replica.attachedClient]).toEqual(["A", null]);
    expect(res.viewChange).toBeNull();
  });

  it("refuses an entry under an inherited id with nothing queued", () => {
    const lost = attached(loaded("abc"));
    const r = attached(holds(restoreFromRecovery(serializeForRecovery(lost), "c2")));
    expect(r.held.get("c1")?.inherited).toBe(true);
    const res = ok(receiveUpdates(r, frame(1, L1, [{ ...peer(3, { from: 0, insert: "a" }, "c1"), seq: 2 }])));
    expect(res.outcome).toBe("mismatch");
    expect(replicaText(res.replica)).toBe("abc");
  });

  it("refuses a peer entry that does not fit S", () => {
    const r = attached(loaded("abc"));
    const res = ok(receiveUpdates(r, frame(1, L1, [peer(4, { from: 0, insert: "a" })])));
    expect(res.outcome).toBe("mismatch");
    expect(res.replica.base).toEqual({ epoch: L1, version: 1 });
  });

  describe("an entry whose changes are not in the wire's shape", () => {
    // Each sums to the two characters the valid entry leaves S at, so a parse of it alone would fit the text.
    const BAD = [[0.5, 1.5], [-1, 3], [[0.5, "q"], [1.5]]];

    it("refuses the whole live frame, committing nothing of the entries before it", () => {
      const r = push(edit(attached(loaded("a")), { from: 1, insert: "b" }));
      for (const changes of BAD) {
        const res = ok(receiveUpdates(r, frame(1, L1, [peer(1, { from: 1, insert: "q" }), { clientID: "p", changes }])));
        expect(res.outcome, JSON.stringify(changes)).toBe("mismatch");
        expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([true, true]);
        expect(res.replica.base).toEqual({ epoch: L1, version: 1 });
        expect(res.replica.synced).toBe(r.synced);
        expect(res.replica.state).toBe(r.state);
        expect(res.viewChange).toBeNull();
        expect(replicaText(res.replica)).toBe("ab");
      }
    });

    it("refuses a resume the same way", () => {
      const r = ok(noteHello(ok(beginAttach(edit(attached(loaded("a")), { from: 1, insert: "b" }))).replica, ["lineage"])).replica;
      for (const changes of BAD) {
        const res = ok(applyResume(r, frame(1, L1, [peer(1, { from: 1, insert: "q" }), { clientID: "p", changes }])));
        expect(res.outcome, JSON.stringify(changes)).toBe("mismatch");
        expect([res.replica.pendingReset, res.replica.poisoned, res.replica.attachingClient]).toEqual([true, true, "c1"]);
        expect(res.replica.base).toEqual({ epoch: L1, version: 1 });
        expect(replicaText(res.replica)).toBe("ab");
      }
    });

    it("refuses a live frame at or below the head, wholly or partly taken, as it refuses one past it, and one with no changes", () => {
      let r = attached(loaded("a"));
      r = ok(receiveUpdates(r, frame(1, L1, [peer(1, { from: 1, insert: "q" }), peer(2, { from: 2, insert: "r" })]))).replica;
      expect(r.base).toEqual({ epoch: L1, version: 3 });
      const missing = { clientID: "p" } as unknown as UpdateJson;
      for (const entry of [...BAD.map((changes) => ({ clientID: "p", changes })), missing]) {
        for (const [name, f] of [
          ["wholly taken", frame(2, L1, [entry])],
          ["taken under a valid entry", frame(1, L1, [peer(1, { from: 1, insert: "q" }), entry])],
          ["taken ahead of a new entry", frame(2, L1, [entry, peer(3, { from: 3, insert: "s" })])],
        ] as const) {
          const res = ok(receiveUpdates(r, f));
          expect([name, JSON.stringify(entry), res.outcome]).toEqual([name, JSON.stringify(entry), "mismatch"]);
          expect([res.replica.pendingReset, res.replica.poisoned, res.replica.base?.version]).toEqual([true, true, 3]);
          expect(replicaText(res.replica)).toBe("aqr");
        }
      }
    });

    it("while asking, leaves theirs as it was and forces a snapshot with the outcome unknown", () => {
      const q = asking();
      for (const changes of BAD) {
        const res = ok(receiveUpdates(q, frame(4, L2, [peer(1, { from: 1, insert: "c" }), { clientID: "p", changes }])));
        expect(res.outcome, JSON.stringify(changes)).toBe("mismatch");
        expect(res.replica.question?.theirs).toEqual(q.question?.theirs);
        expect([res.replica.question?.unknownOutcome, res.replica.pendingReset]).toEqual([true, true]);
      }
    });
  });

  it("skips the taken prefix of a live frame and validates the rest as one", () => {
    let r = attached(loaded("abc"));
    r = ok(receiveUpdates(r, frame(1, L1, [peer(3, { from: 3, insert: "d" }), peer(4, { from: 4, insert: "e" })]))).replica;
    expect(r.base?.version).toBe(3);
    r = push(edit(r, { from: 0, insert: "X" }));
    // In the wire's shape, but not stepped again: applied to S now it would not fit.
    const taken = peer(4, { from: 4, insert: "e" });
    const bad = ok(receiveUpdates(r, frame(2, L1, [taken, peer(5, { from: 5, insert: "f" }), { ...echo(queueOf(r)[0]), seq: 9 }])));
    expect(bad.outcome).toBe("mismatch");
    expect(bad.replica.base?.version).toBe(3);
    expect(bad.replica.synced?.toString()).toBe("abcde");
    expect(replicaText(bad.replica)).toBe("Xabcde");

    const good = ok(receiveUpdates(r, frame(2, L1, [taken, peer(5, { from: 5, insert: "f" })])));
    expect(good.outcome).toBe("applied");
    expect(good.replica.base?.version).toBe(4);
    expect(replicaText(good.replica)).toBe("Xabcdef");
  });

  it("raises no watermark on a peer-only frame, with a sent update not yet confirmed", () => {
    let r = push(edit(attached(loaded("abc")), { from: 0, insert: "X" }));
    r = ok(receiveUpdates(r, frame(1, L1, [echo(queueOf(r)[0])]))).replica;
    r = push(edit(r, { from: 4, insert: "Y" }));
    expect(r.held.get("c1")).toMatchObject({ sentUpTo: 2, landedUpTo: 1, landedEpoch: L1 });
    const held = r.held;
    const res = ok(receiveUpdates(r, frame(2, L1, [peer(4, { from: 0, insert: "!" })])));
    expect(res.outcome).toBe("applied");
    expect(res.replica.held).toBe(held);
  });

  describe("a peer carriage return stops the replica before anything commits", () => {
    const entries = [peer(3, { from: 3, insert: "d" }), crPeer(4)];

    it("in a resume", () => {
      let r = edit(loaded("abc"), { from: 0, insert: "X" });
      r = ok(noteHello(ok(beginAttach(r)).replica, ["lineage"])).replica;
      const res = ok(applyResume(r, frame(1, L1, entries)));
      expect(res.outcome).toBe("stopped");
      expect(res.replica.stopped).toBe("crlf");
      expect(replicaText(res.replica)).toBe("Xabc");
      expect(res.replica.held).toBe(r.held);
      expect([res.replica.base, res.replica.synced, res.replica.attachedClient]).toEqual([null, null, null]);
      expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toBeNull();
    });

    it("in a live frame", () => {
      const r = edit(attached(loaded("abc")), { from: 0, insert: "X" });
      const res = ok(receiveUpdates(r, frame(1, L1, entries)));
      expect(res.outcome).toBe("stopped");
      expect(replicaText(res.replica)).toBe("Xabc");
      expect(res.replica.held).toBe(r.held);
      expect(serializeForRecovery(res.replica)).toMatchObject({ synced: null, text: "Xabc", queue: [], question: null });
    });

    it("in a refresh while asking", () => {
      const r = asking();
      const res = ok(receiveUpdates(r, frame(4, L2, [peer(1, { from: 1, insert: "c" }), crPeer(2)])));
      expect(res.outcome).toBe("stopped");
      expect(res.replica.stopped).toBe("crlf");
      expect(replicaText(res.replica)).toBe("aX");
      expect([res.replica.question, res.replica.base, res.replica.synced]).toEqual([null, null, null]);
      expect(serializeForRecovery(res.replica)).toMatchObject({ text: "aX", queue: [], question: null });
    });
  });
});

describe("attach answers", () => {
  it("are consumed once: a later resume is ignored and a snapshot while attached resyncs", () => {
    const r = attached(loaded("abc"));
    expect([r.attachingClient, r.attachedClient]).toEqual([null, "c1"]);
    expect(ok(applyResume(r, frame(1, L1, []))).outcome).toBe("ignored");
    const fanned = ok(applyReset(r, snap("abc", 1, L1, "gap", 0)));
    expect(fanned.outcome).toBe("resync");
    expect(fanned.replica).toBe(r);
    const detached = ok(noteDetached(r)).replica;
    const unattached = ok(applyReset(detached, snap("abc", 1, L1, "gap", 0)));
    expect(unattached.outcome).toBe("ignored");
    expect(unattached.replica).toBe(detached);
    expect(ok(applyReset(r, { type: "snapshot", path: "n.md", doc: "abc", version: 1, epoch: L1, dirty: false, conflicted: false, mtime_ns: null, cursors: [] } as SnapshotFrame)).outcome).toBe("resync");
  });

  it("are consumed by every snapshot row", () => {
    const pending = ok(beginAttach(edit(attached(loaded("a\nb")), { from: 0, insert: "X" }))).replica;
    const answers: [SnapshotFrame, string][] = [
      [snap("a\r\nb", 2, L1, "gap", 0), "stopped"],
      [snap("Xa\nb", 2, L1, "gap", 0), "adopted"],
      [snap("a\nc", 2, L2, "lineage", 0), "asked"],
    ];
    for (const [f, outcome] of answers) {
      const res = ok(applyReset(pending, f));
      expect(res.outcome).toBe(outcome);
      expect([res.replica.attachingClient, res.replica.attachedClient]).toEqual([null, "c1"]);
    }
    const refreshed = ok(applyReset(ok(beginAttach(asking())).replica, snap("bc", 5, L2, "gap", 0)));
    expect(refreshed.outcome).toBe("refreshed");
    expect([refreshed.replica.attachingClient, refreshed.replica.attachedClient]).toEqual([null, "c1"]);
    expect(ok(applyReset(refreshed.replica, snap("bc", 5, L2, "gap", 0))).outcome).toBe("resync");
  });
});

describe("resume boundaries", () => {
  function attaching(): Replica {
    let r = edit(loaded("abc", { epoch: L1, version: 5 }), { from: 0, insert: "X" });
    r = ok(beginAttach(r)).replica;
    return ok(noteHello(r, ["lineage"])).replica;
  }

  it("takes updates: [] at the target as the attach's answer", () => {
    const r = attaching();
    const res = ok(applyResume(r, frame(5, L1, [])));
    expect(res.outcome).toBe("resumed");
    expect(res.replica.attachedClient).toBe("c1");
    expect(res.replica.revision).toBe(r.revision);
    expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch?.version).toBe(5);
  });

  it("steps a resume's entries from the target", () => {
    const res = ok(applyResume(attaching(), frame(5, L1, [peer(3, { from: 3, insert: "d" })])));
    expect(res.outcome).toBe("resumed");
    expect(replicaText(res.replica)).toBe("Xabcd");
    expect(res.replica.base).toEqual({ epoch: L1, version: 6 });
  });

  it("answers resync to a resume that does not start exactly at the target", () => {
    const r = attaching();
    const entries = [peer(3, { from: 3, insert: "d" }), peer(4, { from: 4, insert: "e" })];
    for (const f of [frame(4, L1, entries), frame(4, L1, []), frame(6, L1, []), frame(5, L2, [])]) {
      const res = ok(applyResume(r, f));
      expect(res.outcome).toBe("resync");
      expect(res.replica).toBe(r);
    }
  });

  it("ignores a resume while a reset is pending", () => {
    let r = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    r = ok(noteError(r, "bad-seq")).replica;
    r = ok(beginAttach(r)).replica;
    const res = ok(applyResume(r, frame(1, L1, [])));
    expect(res.outcome).toBe("ignored");
    expect(res.replica.attachedClient).toBeNull();
    expect(res.replica.pendingReset).toBe(true);
  });

  it("skips or refuses live frames by where they start", () => {
    const r = attached(loaded("abc", { epoch: L1, version: 5 }));
    expect(ok(receiveUpdates(r, frame(4, L1, [peer(3, { from: 0, insert: "a" })]))).outcome).toBe("ignored");
    expect(ok(receiveUpdates(r, frame(6, L1, [peer(3, { from: 0, insert: "a" })]))).outcome).toBe("resync");
    expect(ok(receiveUpdates(r, frame(5, L2, [peer(3, { from: 0, insert: "a" })]))).outcome).toBe("resync");
  });

  it("answers resync with no target identity", () => {
    let r = loaded("abc", null);
    r = ok(noteHello(ok(beginAttach(r)).replica, ["lineage"])).replica;
    expect(ok(applyResume(r, frame(0, L1, []))).outcome).toBe("resync");
    expect(ok(receiveUpdates(r, frame(0, L1, [peer(3, { from: 0, insert: "a" })]))).outcome).toBe("resync");
  });
});

describe("inherited ids", () => {
  it("are kept across another epoch and two restores, and dropped on the allocator's first confirmation", () => {
    // A queues A/1 over `a` in L1; its copy is restored as B, which meets L2.
    const a = edit(attached(loaded("a", { epoch: L1, version: 1 }, "100", "A")), { from: 1, insert: "X" });
    let b = holds(restoreFromRecovery(serializeForRecovery(a), "B"));
    b = ok(noteHello(ok(beginAttach(b)).replica, ["lineage"])).replica;
    b = ok(applyReset(b, snap("b", 3, L2, "lineage", 0))).replica;
    expect(b.question?.why).toBe("lineage");
    // Keep mine: T `aX` and theirs `b` conflict over S `a`, so B rebuilds at
    // theirs with one update of its own.
    b = ok(resolveQuestion(b, "mine")).replica;
    expect(queueOf(b).map((u) => [u.client, u.seq])).toEqual([["B", 1]]);
    expect(b.held.has("A")).toBe(true);
    expect(needsReattach(b)).toBe(true);

    let d = holds(restoreFromRecovery(serializeForRecovery(b), "C"));
    d = holds(restoreFromRecovery(serializeForRecovery(d), "D"));
    expect([...d.held.keys()].sort()).toEqual(["A", "B", "C", "D"]);

    d = push(attached(d));
    d = ok(receiveUpdates(d, frame(3, L2, [echo(queueOf(d)[0])]))).replica;
    expect(queueOf(d)).toEqual([]);
    expect([...d.held.keys()].sort()).toEqual(["A", "B", "C", "D"]);

    d = edit(d, { from: 0, insert: "!" });
    expect(needsReattach(d)).toBe(true);
    d = push(attached(d));
    const landed = ok(receiveUpdates(d, frame(4, L2, [echo(queueOf(d)[0])])));
    expect([...landed.replica.held.keys()]).toEqual(["D"]);
    expect(landed.replica.revision).toBeGreaterThan(d.revision);
  });
});

describe("errors, detaches and stops", () => {
  it("detaches on every error and marks a mismatch on bad-seq and behind-receipt", () => {
    const r = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    for (const reason of ["superseded", "wrong-epoch", "not-recorded", "bad-seq", "behind-receipt"]) {
      const res = ok(noteError(r, reason));
      const mismatch = reason === "bad-seq" || reason === "behind-receipt";
      expect(res.outcome).toBe(mismatch ? "mismatch" : "detached");
      expect(res.reason).toBe(reason);
      expect([res.replica.attachingClient, res.replica.attachedClient, res.replica.lineageServer]).toEqual([null, null, false]);
      expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([mismatch, mismatch]);
      expect(replicaText(res.replica)).toBe("Xabc");
    }
    const detached = ok(noteDetached(r));
    expect(detached.outcome).toBe("detached");
    expect([detached.replica.attachedClient, detached.replica.lineageServer]).toEqual([null, false]);
    expect(detached.replica.revision).toBe(r.revision);
  });

  it("requests a snapshot without poisoning, and a reset that settles clears the request", () => {
    const r = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    const requested = ok(requestSnapshot(r));
    expect(requested.outcome).toBe("requested");
    expect([requested.replica.pendingReset, requested.replica.poisoned]).toEqual([true, false]);
    expect(requested.replica.revision).toBe(r.revision + 1);
    expect(blocksPublication(requested.replica)).toBe(true);
    const again = ok(requestSnapshot(requested.replica));
    expect(again.outcome).toBe("ignored");
    expect(again.replica).toBe(requested.replica);
    const stopped = ok(stopReplica(r, "moved")).replica;
    expect(ok(requestSnapshot(stopped)).replica).toBe(stopped);

    const attach = ok(beginAttach(requested.replica));
    expect(attach.query.snapshot).toBe(1);
    // Unpoisoned, an unsent queue over an unchanged S is pushed again
    // rather than asked about.
    const reset = ok(applyReset(attach.replica, snap("abc", 1, L1, "gap", 0)));
    expect(reset.outcome).toBe("push");
    expect([reset.replica.pendingReset, reset.replica.question]).toEqual([false, null]);
    expect(queueOf(reset.replica).map((u) => u.seq)).toEqual([1]);
  });

  it("stops on a hello without the cap or the sync route's 404, keeping T", () => {
    const r = edit(loaded("abc"), { from: 0, insert: "X" });
    for (const res of [ok(noteHello(r, undefined)), ok(noteHello(r, ["other"])), ok(noteSyncRoute404(r))]) {
      expect(res.outcome).toBe("stopped");
      expect(res.replica.stopped).toBe("older-server");
      expect(replicaText(res.replica)).toBe("Xabc");
      expect([res.replica.base, res.replica.synced]).toEqual([null, null]);
      expect(serializeForRecovery(res.replica)).toMatchObject({ base: null, synced: null, queue: [], text: "Xabc" });
    }
  });

  it("keeps the first stop's reason", () => {
    const r = attached(loaded("abc"));
    const stopped = ok(receiveUpdates(r, frame(1, L1, [crPeer(3)]))).replica;
    expect(stopped.stopped).toBe("crlf");
    for (const res of [ok(noteHello(stopped, [])), ok(noteSyncRoute404(stopped))]) {
      expect(res.outcome).toBe("ignored");
      expect(res.replica).toBe(stopped);
    }
  });

  it("paces on push replies of its own lineage and resyncs on another's", () => {
    const r = attached(loaded("abc"));
    expect(ok(noteServerFrame(r, { type: "push-ok", version: 2, epoch: L1 })).outcome).toBe("ignored");
    expect(ok(noteServerFrame(r, { type: "push-stale", version: 2, epoch: L1 })).outcome).toBe("ignored");
    expect(ok(noteServerFrame(r, { type: "push-ok", version: 2, epoch: L2 })).outcome).toBe("resync");
    expect(ok(noteServerFrame(r, { type: "push-stale", version: 2 })).outcome).toBe("resync");
  });

  it("takes push-failed on its target as a failure that keeps the queue, its sent bound and the attachment", () => {
    const r = push(edit(attached(loaded("abc")), { from: 0, insert: "X" }));
    const failed = ok(noteServerFrame(r, { type: "push-failed", version: 1, epoch: L1, message: "no space" }));
    expect(failed.outcome).toBe("failed");
    expect(failed.replica).toBe(r);
    expect(failed.viewChange).toBeNull();
    expect(queueOf(failed.replica).map((u) => u.seq)).toEqual([1]);
    expect(failed.replica.held.get("c1")?.sentUpTo).toBe(1);
    expect(failed.replica.attachedClient).toBe("c1");
    for (const epoch of [L2, undefined]) {
      const other = ok(noteServerFrame(r, { type: "push-failed", version: 1, epoch, message: "no space" }));
      expect(other.outcome).toBe("resync");
      expect(other.replica).toBe(r);
    }
    // Asking, the target is theirs.
    const q = asking();
    expect(ok(noteServerFrame(q, { type: "push-failed", version: 4, epoch: L2, message: "x" })).outcome).toBe("failed");
    expect(ok(noteServerFrame(q, { type: "push-failed", version: 4, epoch: L1, message: "x" })).outcome).toBe("resync");
    const stopped = ok(noteHello(r, undefined)).replica;
    expect(ok(noteServerFrame(stopped, { type: "push-failed", version: 1, epoch: L1, message: "x" })).outcome).toBe("ignored");
  });

  it("stops for a move or a version overflow, keeping T, and keeps the first stop's reason", () => {
    const r = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    for (const why of ["moved", "version-overflow"] as const) {
      const res = ok(stopReplica(r, why));
      expect(res.outcome).toBe("stopped");
      expect(res.replica.stopped).toBe(why);
      expect(res.viewChange).toBeNull();
      expect(replicaText(res.replica)).toBe("Xabc");
      expect([res.replica.base, res.replica.synced, res.replica.poisoned]).toEqual([null, null, false]);
      expect(res.replica.held).toBe(r.held);
      expect(serializeForRecovery(res.replica)).toMatchObject({ base: null, synced: null, queue: [], text: "Xabc" });
      expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).outcome).toBe("none");
      const again = ok(stopReplica(res.replica, "older-server"));
      expect(again.outcome).toBe("ignored");
      expect(again.replica).toBe(res.replica);
    }
    const asked = ok(stopReplica(asking(), "moved"));
    expect(replicaText(asked.replica)).toBe("aX");
    expect(asked.replica.question).toBeNull();
  });
});

describe("authority positions", () => {
  const MAX = Number.MAX_SAFE_INTEGER;
  /// Positions no attach can name: past the safe integers, negative, fractional.
  const UNSAFE = [MAX + 1, -1, 1.5];

  it("a load at one starts stopped, keeping its text, and attaches naming no version", () => {
    for (const version of UNSAFE) {
      const r = loaded("abc", { epoch: L1, version });
      expect(r.stopped, String(version)).toBe("version-overflow");
      expect([r.base, r.synced]).toEqual([null, null]);
      expect(replicaText(r)).toBe("abc");
      expect(beginAttach(r).query).toEqual({ client: "c1", mtime_ns: "100" });
    }
    const top = loaded("abc", { epoch: L1, version: MAX });
    expect(top.stopped).toBeNull();
    expect(beginAttach(top).query.version).toBe(MAX);
  });

  it("a snapshot at one stops the replica with T kept", () => {
    const r = ok(beginAttach(edit(attached(loaded("a")), { from: 1, insert: "X" }))).replica;
    for (const version of UNSAFE) {
      const res = ok(applyReset(r, snap("b", version, L1, "gap", 0)));
      expect(res.outcome, String(version)).toBe("stopped");
      expect(res.replica.stopped).toBe("version-overflow");
      expect(replicaText(res.replica)).toBe("aX");
    }
  });

  it("an updates frame at one stops the replica, live or as a resume", () => {
    const live = edit(attached(loaded("a")), { from: 1, insert: "X" });
    const resuming = ok(noteHello(ok(beginAttach(live)).replica, ["lineage"])).replica;
    for (const version of UNSAFE) {
      for (const res of [ok(receiveUpdates(live, frame(version, L1, []))), ok(applyResume(resuming, frame(version, L1, [])))]) {
        expect(res.outcome, String(version)).toBe("stopped");
        expect(res.replica.stopped).toBe("version-overflow");
        expect(replicaText(res.replica)).toBe("aX");
      }
    }
  });

  it("a frame that would step past the last safe position stops the replica before any entry lands", () => {
    // At the last safe position by a snapshot, one more entry is past it.
    const at = ok(applyReset(ok(beginAttach(attached(loaded("a")))).replica, snap("a", MAX, L1, "gap", 0)));
    expect(at.replica.base).toEqual({ epoch: L1, version: MAX });
    const over = ok(receiveUpdates(at.replica, frame(MAX, L1, [peer(1, { from: 1, insert: "!" })])));
    expect(over.outcome).toBe("stopped");
    expect(over.replica.stopped).toBe("version-overflow");
    expect(replicaText(over.replica)).toBe("a");

    // One below it, a resume of two entries is past it and a resume of one reaches it.
    const below = ok(noteHello(ok(beginAttach(loaded("a", { epoch: L1, version: MAX - 1 }))).replica, ["lineage"])).replica;
    const entries = [peer(1, { from: 1, insert: "!" }), peer(2, { from: 2, insert: "?" })];
    const two = ok(applyResume(below, frame(MAX - 1, L1, entries)));
    expect([two.outcome, two.replica.stopped, replicaText(two.replica)]).toEqual(["stopped", "version-overflow", "a"]);
    const one = ok(applyResume(below, frame(MAX - 1, L1, entries.slice(0, 1))));
    expect([one.outcome, one.replica.stopped, replicaText(one.replica)]).toEqual(["resumed", null, "a!"]);
    expect(one.replica.base).toEqual({ epoch: L1, version: MAX });
  });

  it("a push reply at one stops the replica, in any lineage", () => {
    const r = push(edit(attached(loaded("a")), { from: 1, insert: "X" }));
    const replies: (PushOkFrame | PushStaleFrame | PushFailedFrame)[] = [
      { type: "push-ok", version: MAX + 1, epoch: L1 },
      { type: "push-stale", version: -1, epoch: L1 },
      { type: "push-failed", version: 1.5, epoch: L1, message: "x" },
      { type: "push-ok", version: MAX + 1, epoch: L2 },
    ];
    for (const f of replies) {
      const res = ok(noteServerFrame(r, f));
      expect(res.outcome, JSON.stringify(f)).toBe("stopped");
      expect(res.replica.stopped).toBe("version-overflow");
      expect(replicaText(res.replica)).toBe("aX");
    }
    expect(ok(noteServerFrame(r, { type: "push-ok", version: MAX, epoch: L1 })).outcome).toBe("ignored");
  });
});

describe("publication", () => {
  it("is blocked by a question, a pending or poisoned reset, a distrusted id or a stop, and only then", () => {
    const live = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    expect(blocksPublication(live)).toBe(false);
    expect(ok(buildPushBatch(live, OPEN_BOUNDS)).outcome).toBe("sent");
    const blocked: [string, Replica][] = [
      ["question", asking()],
      ["pending reset", { ...live, pendingReset: true }],
      ["poisoned", { ...live, poisoned: true }],
      ["distrusted", ok(distrust(live, ["c1"])).replica],
      ["stopped", ok(stopReplica(live, "moved")).replica],
    ];
    for (const [name, r] of blocked) {
      expect(blocksPublication(r), name).toBe(true);
      const res = ok(buildPushBatch(r, OPEN_BOUNDS));
      expect(res, name).toMatchObject({ outcome: "none", batch: null, blocking: null });
      expect(res.replica, name).toBe(r);
    }
  });
});

describe("markRecoveryStored", () => {
  it("records only a revision the replica reached and newer than the last stored", () => {
    let r = attached(loaded("abc"));
    r = edit(r, { from: 0, insert: "1" });
    r = edit(r, { from: 0, insert: "2" });
    expect(r.revision).toBe(2);
    expect(ok(markRecoveryStored(r, 3)).outcome).toBe("ignored");
    const stored = ok(markRecoveryStored(r, 2));
    expect(stored.outcome).toBe("stored");
    expect([stored.replica.storedRevision, stored.replica.revision]).toEqual([2, 2]);
    expect(ok(markRecoveryStored(stored.replica, 1)).replica.storedRevision).toBe(2);
    expect(ok(markRecoveryStored(stored.replica, 2)).outcome).toBe("ignored");
    const late = ok(markRecoveryStored(ok(markRecoveryStored(r, 1)).replica, 2));
    expect(late.replica.storedRevision).toBe(2);
  });
});
