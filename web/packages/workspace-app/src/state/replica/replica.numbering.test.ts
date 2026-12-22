import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  actingIds,
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  buildPushBatch,
  holdInput,
  lineageOf,
  loadReplica,
  markRetirementSpent,
  MAX_SEQ,
  noteHello,
  numberHeldInput,
  queueOf,
  receiveUpdates,
  rekey,
  replicaDoc,
  replicaText,
  resolveQuestion,
  restoreFromRecovery,
  serializeForRecovery,
  stopReplica,
  unprovedRetirements,
  type QueuedUpdate,
  type Replica,
  type ResetOutcome,
  type Step,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import { readReplicaCopy, type Landed, type ResetReason, type SnapshotFrame, type UpdateJson, type UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const L2 = "2".repeat(32);

/// A text's lines are the ones its string spells: no line holds an LF.
function spelled(t: Text): void {
  expect(t.lines).toBe(t.toString().split("\n").length);
}

/// The replica's invariants with numbering: T is S with the queue and then any held input applied, a replica with no S holds no queue and no input, the allocator's next number is one past its last and never past `MAX_SEQ`, and no queued number reaches it.
function holds(r: Replica): Replica {
  spelled(r.state.doc);
  if (r.synced !== null) spelled(r.synced);
  if (r.question !== null) expect(replicaText(r)).not.toBe(r.question.theirs.text.toString());
  const own = r.held.get(r.clientId);
  expect(own).toBeDefined();
  expect(r.nextSeq).toBe(own!.minted + 1);
  expect(r.nextSeq).toBeLessThanOrEqual(MAX_SEQ);
  const queue = queueOf(r);
  if (r.synced === null) {
    expect(queue).toEqual([]);
    expect(r.heldInput).toBeNull();
    return r;
  }
  let t = r.synced;
  for (const u of queue) {
    expect(u.seq).toBeLessThan(MAX_SEQ);
    t = u.changes.apply(t);
  }
  if (r.heldInput !== null) t = r.heldInput.apply(t);
  expect(t.toString()).toBe(replicaText(r));
  return r;
}

function ok<S extends { replica: Replica }>(step: S): S {
  holds(step.replica);
  return step;
}

function loaded(content: string, id = "c1"): Replica {
  return holds(loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
  }, id));
}

/// `r` with `next - 1` numbers given out under its allocator, every one landed in L1: a page that has numbered that many edits before.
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
  const at = s.question !== null ? s.question.theirs : s.base!;
  return ok(applyResume(s, frame(at.version, at.epoch, []))).replica;
}

function local(r: Replica, spec: ChangeSpec): Step<string> {
  return ok(applyLocalTransaction(r, ChangeSet.of(spec, replicaDoc(r).length)));
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return local(r, spec).replica;
}

function peer(len: number, spec: ChangeSpec): UpdateJson {
  return { clientID: "p", changes: ChangeSet.of(spec, len).toJSON() };
}

function echo(u: QueuedUpdate): UpdateJson {
  return { clientID: u.client, changes: u.changes.toJSON(), seq: u.seq };
}

function push(r: Replica): Replica {
  const sent = ok(buildPushBatch(r, OPEN_BOUNDS));
  expect(sent.batch).not.toBeNull();
  return sent.replica;
}

function answer(r: Replica, f: SnapshotFrame): Step<ResetOutcome> {
  return ok(applyReset(attaching(r), f));
}

function seqs(r: Replica): [string, number][] {
  return queueOf(r).map((u) => [u.client, u.seq]);
}

/// S `a\nb\nc\nd` with T editing line 1 numbered `next`; `MERGE_N` edits line 3, so the two merge cleanly.
function beforeMerge(next: number): Replica {
  return edit(attached(numbered(loaded("a\nb\nc\nd"), next)), { from: 0, to: 1, insert: "A" });
}
const MERGE_N = snap("a\nb\nC\nd", 2, L1, "gap", "unknown");

describe("the last number", () => {
  it("a typed edit takes MAX - 1 and the next is held, never numbered MAX", () => {
    const r = attached(numbered(loaded("abc"), MAX_SEQ - 1));
    const last = local(r, { from: 0, insert: "X" });
    expect(last.outcome).toBe("queued");
    expect(seqs(last.replica)).toEqual([["c1", MAX_SEQ - 1]]);
    expect(last.replica.nextSeq).toBe(MAX_SEQ);

    const held = local(last.replica, { from: 4, insert: "Y" });
    expect(held.outcome).toBe("held");
    expect(held.viewChange).toBeNull();
    expect(seqs(held.replica)).toEqual([["c1", MAX_SEQ - 1]]);
    expect(held.replica.nextSeq).toBe(MAX_SEQ);
    expect(replicaText(held.replica)).toBe("XabcY");
    expect(held.replica.state.doc.toString()).toBe("Xabc");
    expect(held.replica.revision).toBe(last.replica.revision + 1);

    // Every later edit joins the held input, in order.
    const more = local(held.replica, { from: 5, insert: "Z" });
    expect(more.outcome).toBe("held");
    expect(replicaText(more.replica)).toBe("XabcYZ");
    expect(seqs(more.replica)).toEqual([["c1", MAX_SEQ - 1]]);
  });

  it("is the last safe integer: 2^53 - 2 is the last number given out and 2^53 - 1 is never one", () => {
    const r = attached(numbered(loaded("abc"), 2 ** 53 - 2));
    const last = local(r, { from: 0, insert: "X" });
    expect(last.outcome).toBe("queued");
    expect(seqs(last.replica)).toEqual([["c1", 9007199254740990]]);
    expect(last.replica.nextSeq).toBe(9007199254740991);
    const held = local(last.replica, { from: 4, insert: "Y" });
    expect(held.outcome).toBe("held");
    expect(seqs(held.replica)).toEqual([["c1", 9007199254740990]]);
    expect(held.replica.nextSeq).toBe(9007199254740991);
  });

  it("with nothing of the allocator's queued at MAX, asks for a rekey and changes nothing", () => {
    const r = attached(numbered(loaded("abc"), MAX_SEQ));
    const res = local(r, { from: 0, insert: "X" });
    expect(res.outcome).toBe("rekey");
    expect(res.replica).toBe(r);
    expect(res.viewChange).toBeNull();

    const keyed = ok(rekey(r, "c2")).replica;
    const queued = local(keyed, { from: 0, insert: "X" });
    expect(queued.outcome).toBe("queued");
    expect(seqs(queued.replica)).toEqual([["c2", 1]]);
  });

  it("a clean merge mints MAX - 1, and asks at MAX instead of minting", () => {
    const merged = answer(beforeMerge(MAX_SEQ - 2), MERGE_N);
    expect(merged.outcome).toBe("merged");
    expect(replicaText(merged.replica)).toBe("A\nb\nC\nd");
    expect(seqs(merged.replica)).toEqual([["c1", MAX_SEQ - 1]]);
    expect(merged.replica.nextSeq).toBe(MAX_SEQ);

    const r = beforeMerge(MAX_SEQ - 1);
    expect(r.nextSeq).toBe(MAX_SEQ);
    const asked = answer(r, MERGE_N);
    expect(asked.outcome).toBe("asked");
    expect(asked.replica.question).toMatchObject({ why: "conflict", unknownOutcome: false });
    expect(asked.replica.question?.base?.toString()).toBe("a\nb\nc\nd");
    expect(asked.replica.question?.theirs.text.toString()).toBe("a\nb\nC\nd");
    expect(replicaText(asked.replica)).toBe("A\nb\nc\nd");
    expect(queueOf(asked.replica)).toEqual([]);
    expect(asked.replica.nextSeq).toBe(MAX_SEQ);
  });

  it("a clean merge that equals N still adopts at MAX: adopting mints nothing", () => {
    const res = answer(beforeMerge(MAX_SEQ - 1), snap("A\nb\nc\nD", 2, L1, "gap", "unknown"));
    expect(res.outcome).toBe("adopted");
    expect(replicaText(res.replica)).toBe("A\nb\nc\nD");
  });

  it("a merge that asks at MAX retires the run, which lineage counts and which stays unproved and acting beside Keep's fresh run until it is marked spent", () => {
    const asked = answer(beforeMerge(MAX_SEQ - 1), MERGE_N).replica;
    expect(asked.question?.why).toBe("conflict");
    expect(asked.retired).toEqual(new Map([["c1", MAX_SEQ - 1]]));
    expect(unprovedRetirements(asked)).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }]);
    expect(lineageOf(asked)).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }]);

    const kept = ok(resolveQuestion(asked, "mine", "c2")).replica;
    expect(seqs(kept)).toEqual([["c2", 1]]);
    expect(lineageOf(kept)).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }, { id: "c2", upTo: 1 }]);
    expect(unprovedRetirements(kept)).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }]);
    expect(new Set(actingIds(kept))).toEqual(new Set(["c1", "c2"]));

    const proved = ok(markRetirementSpent(kept, { id: "c1", upTo: MAX_SEQ - 1 })).replica;
    expect(unprovedRetirements(proved)).toEqual([]);
    expect(lineageOf(proved)).toEqual(lineageOf(kept));
    expect([...actingIds(proved)]).toEqual(["c2"]);
  });

  it("carries a pending reset into the question asked at MAX", () => {
    const asked = answer({ ...beforeMerge(MAX_SEQ - 1), pendingReset: true }, MERGE_N);
    expect(asked.replica.question).toMatchObject({ why: "conflict", unknownOutcome: true });
  });

  it("Keep mine mints MAX - 1, and at MAX rekeys to a fresh id or does nothing without one", () => {
    // T `aX` over S `a`; theirs `b` in another lineage.
    const asking = (next: number) => {
      const r = edit(attached(numbered(loaded("a"), next)), { from: 1, insert: "X" });
      const res = answer(r, snap("b", 4, L2, "lineage", 0));
      expect(res.replica.question?.why).toBe("lineage");
      return res.replica;
    };
    const last = ok(resolveQuestion(asking(MAX_SEQ - 2), "mine"));
    expect(last.outcome).toBe("push");
    expect(seqs(last.replica)).toEqual([["c1", MAX_SEQ - 1]]);
    expect(last.replica.nextSeq).toBe(MAX_SEQ);

    const r = asking(MAX_SEQ - 1);
    expect(r.nextSeq).toBe(MAX_SEQ);
    for (const res of [ok(resolveQuestion(r, "mine")), ok(resolveQuestion(r, "mine", "c1"))]) {
      expect(res.outcome).toBe("ignored");
      expect(res.replica).toBe(r);
      expect(res.notChosen).toBeNull();
    }
    const keyed = ok(resolveQuestion(r, "mine", "c2"));
    expect(keyed.outcome).toBe("push");
    expect(keyed.notChosen).toBe("b");
    expect(replicaText(keyed.replica)).toBe("aX");
    expect(keyed.replica.synced?.toString()).toBe("b");
    expect(seqs(keyed.replica)).toEqual([["c2", 1]]);
    expect(queueOf(keyed.replica)[0].built).toBe(true);
    expect(keyed.replica.clientId).toBe("c2");
    expect(keyed.replica.nextSeq).toBe(2);
    expect(keyed.replica.held.get("c1")).toMatchObject({ minted: MAX_SEQ - 1, inherited: false });
    expect(keyed.replica.held.get("c2")).toMatchObject({ minted: 1, sentUpTo: 0, inherited: false });
    expect([keyed.replica.attachingClient, keyed.replica.attachedClient]).toEqual([null, null]);

    // Use the current text mints nothing, so it needs no fresh id.
    expect(ok(resolveQuestion(r, "theirs")).outcome).toBe("adopted");
  });

  it("a copy stored at MAX reads back and restores", () => {
    const r = edit(attached(numbered(loaded("abc"), MAX_SEQ - 1)), { from: 0, insert: "X" });
    const copy = readReplicaCopy(JSON.parse(JSON.stringify(serializeForRecovery(r))));
    expect(copy).not.toBeNull();
    expect(copy!.nextSeq).toBe(MAX_SEQ);
    expect(copy!.queue.map((u) => u.seq)).toEqual([MAX_SEQ - 1]);
    const back = holds(restoreFromRecovery(copy!, "c2"));
    expect(back.held.get("c1")).toMatchObject({ minted: MAX_SEQ - 1, sentUpTo: MAX_SEQ - 1, inherited: true });
    expect(back.nextSeq).toBe(1);
  });
});

describe("rekey", () => {
  it("moves numbering to a fresh id from 1 once the allocator has nothing queued", () => {
    const r = attached(numbered(loaded("abc"), MAX_SEQ));
    const res = ok(rekey(r, "c2"));
    expect(res.outcome).toBe("rekeyed");
    expect(res.viewChange).toBeNull();
    const k = res.replica;
    expect(k.clientId).toBe("c2");
    expect(k.nextSeq).toBe(1);
    expect(k.held.get("c2")).toEqual({ minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: null, inherited: false });
    expect(k.held.get("c1")).toEqual(r.held.get("c1"));
    expect([k.attachingClient, k.attachedClient]).toEqual([null, null]);
    expect(replicaText(k)).toBe("abc");
    expect(k.revision).toBe(r.revision + 1);
    expect(serializeForRecovery(k)).toMatchObject({ clientId: "c2", nextSeq: 1 });
  });

  it("refuses while the allocator has a queued update, or onto an id already held", () => {
    const busy = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    const refused = ok(rekey(busy, "c2"));
    expect(refused.outcome).toBe("ignored");
    expect(refused.replica).toBe(busy);

    const idle = attached(loaded("abc"));
    expect(ok(rekey(idle, "c1")).replica).toBe(idle);
    const keyed = ok(rekey(idle, "c2")).replica;
    expect(ok(rekey(keyed, "c1")).outcome).toBe("ignored");
  });

  it("is not held up by an inherited run queued before the allocator", () => {
    const lost = edit(attached(loaded("abc")), { from: 0, insert: "X" });
    const r = holds(restoreFromRecovery(serializeForRecovery(lost), "c2"));
    expect(seqs(r)).toEqual([["c1", 1]]);
    const res = ok(rekey(r, "c3"));
    expect(res.outcome).toBe("rekeyed");
    expect(seqs(res.replica)).toEqual([["c1", 1]]);
    expect(res.replica.held.get("c1")?.inherited).toBe(true);
  });
});

describe("held input", () => {
  /// S `abc`, c1/MAX-1 inserting X at 0 pushed, then Y typed at the end and held: T `XabcY`.
  function holding(): Replica {
    let r = edit(attached(numbered(loaded("abc"), MAX_SEQ - 1)), { from: 0, insert: "X" });
    r = push(r);
    const res = local(r, { from: 4, insert: "Y" });
    expect(res.outcome).toBe("held");
    return res.replica;
  }

  it("is rebased under peers like a view's lag, and the view moves to the same T", () => {
    const r = holding();
    const apart = ok(receiveUpdates(r, frame(1, L1, [peer(3, { from: 1, insert: "P" })])));
    expect(apart.outcome).toBe("applied");
    expect(replicaText(apart.replica)).toBe("XaPbcY");
    expect(apart.viewChange?.apply(replicaDoc(r)).toString()).toBe("XaPbcY");
    expect(apart.replica.heldInput).not.toBeNull();
    expect(seqs(apart.replica)).toEqual([["c1", MAX_SEQ - 1]]);

    // A peer at the held input's own position lands after it.
    const tie = ok(receiveUpdates(r, frame(1, L1, [peer(3, { from: 3, insert: "Q" })])));
    expect(replicaText(tie.replica)).toBe("XabcYQ");
    expect(tie.viewChange?.apply(replicaDoc(r)).toString()).toBe("XabcYQ");

    // A peer deleting text the held input sits beside keeps the input.
    const cut = ok(receiveUpdates(r, frame(1, L1, [peer(3, { from: 0, to: 3 })])));
    expect(replicaText(cut.replica)).toBe("XY");
    expect(cut.viewChange?.apply(replicaDoc(r)).toString()).toBe("XY");
  });

  it("stays held through the run's echo, and a rekey numbers it as one update", () => {
    let r = holding();
    expect(ok(numberHeldInput(r)).outcome).toBe("none");
    expect(ok(rekey(r, "c2")).outcome).toBe("ignored");
    r = ok(receiveUpdates(r, frame(1, L1, [echo(queueOf(r)[0])]))).replica;
    expect(queueOf(r)).toEqual([]);
    expect(replicaText(r)).toBe("XabcY");
    expect(r.heldInput).not.toBeNull();
    expect(numberHeldInput(r).outcome).toBe("none");

    r = ok(rekey(r, "c2")).replica;
    const numberedHeld = ok(numberHeldInput(r));
    expect(numberedHeld.outcome).toBe("queued");
    expect(numberedHeld.viewChange).toBeNull();
    const q = numberedHeld.replica;
    expect(q.heldInput).toBeNull();
    expect(seqs(q)).toEqual([["c2", 1]]);
    expect(queueOf(q)[0].built).toBe(false);
    expect(replicaText(q)).toBe("XabcY");
    expect(q.nextSeq).toBe(2);
    expect(q.held.get("c2")?.minted).toBe(1);
    expect(q.revision).toBe(r.revision + 1);
    expect(ok(numberHeldInput(q)).outcome).toBe("none");

    // The fresh id attaches and pushes the held input.
    const sent = ok(buildPushBatch(attached(q), OPEN_BOUNDS));
    expect(sent.batch?.updates).toEqual([{ clientID: "c2", changes: [4, [0, "Y"]], seq: 1 }]);
  });

  it("keeps later input behind the held input after a rekey", () => {
    let r = holding();
    r = ok(receiveUpdates(r, frame(1, L1, [echo(queueOf(r)[0])]))).replica;
    r = ok(rekey(r, "c2")).replica;
    const res = local(r, { from: 0, insert: "!" });
    expect(res.outcome).toBe("held");
    expect(queueOf(res.replica)).toEqual([]);
    const q = ok(numberHeldInput(res.replica)).replica;
    expect(seqs(q)).toEqual([["c2", 1]]);
    expect(replicaText(q)).toBe("!XabcY");
  });

  it("stores as text alone, with the held counters, and restores T", () => {
    const r = holding();
    const copy = serializeForRecovery(r);
    expect(copy).toMatchObject({ synced: null, base: null, queue: [], text: "XabcY", question: null, nextSeq: MAX_SEQ });
    expect(copy.held.c1).toEqual({ minted: MAX_SEQ - 1, sentUpTo: MAX_SEQ - 1, landedUpTo: MAX_SEQ - 2, landedEpoch: L1 });
    const read = readReplicaCopy(JSON.parse(JSON.stringify(copy)));
    expect(read).not.toBeNull();
    const back = holds(restoreFromRecovery(read!, "c2"));
    expect(replicaText(back)).toBe("XabcY");
    expect(back.synced).toBeNull();
  });

  it("is kept whole by a stop", () => {
    const res = ok(stopReplica(holding(), "version-overflow"));
    expect(res.outcome).toBe("stopped");
    expect(replicaText(res.replica)).toBe("XabcY");
    expect(res.replica.heldInput).toBeNull();
    expect(serializeForRecovery(res.replica)).toMatchObject({ text: "XabcY", queue: [] });
  });

  it("is folded into T when a built update's touch asks, and adopts when theirs is T", () => {
    // A clean merge at MAX - 1 queues c1/MAX-1 built over N `a\nb\nC\nd`, replacing line 1; `!` typed after it is held.
    let r = answer(beforeMerge(MAX_SEQ - 2), MERGE_N).replica;
    expect(queueOf(r)[0]).toMatchObject({ seq: MAX_SEQ - 1, built: true });
    r = local(r, { from: 7, insert: "!" }).replica;
    expect(replicaText(r)).toBe("A\nb\nC\nd!");

    const touch = peer(7, { from: 0, to: 1, insert: "x" });
    const asked = ok(receiveUpdates(r, frame(2, L1, [touch])));
    expect(asked.outcome).toBe("asked");
    expect(asked.replica.question?.why).toBe("combine");
    expect(asked.replica.question?.theirs.text.toString()).toBe("x\nb\nC\nd");
    expect(replicaText(asked.replica)).toBe("A\nb\nC\nd!");
    expect(asked.replica.heldInput).toBeNull();

    const same = peer(7, [{ from: 0, to: 1, insert: "A" }, { from: 7, insert: "!" }]);
    const adopted = ok(receiveUpdates(r, frame(2, L1, [same])));
    expect(adopted.outcome).toBe("applied");
    expect(adopted.viewChange).toBeNull();
    expect(adopted.replica.synced?.toString()).toBe("A\nb\nC\nd!");
    expect(adopted.replica.heldInput).toBeNull();
    expect(queueOf(adopted.replica)).toEqual([]);

    // A peer apart from the built update steps first and moves T, held input included; the touch then brings theirs to that T.
    const apart = peer(7, { from: 5, insert: "z" });
    const after = peer(8, [{ from: 0, to: 1, insert: "A" }, { from: 8, insert: "!" }]);
    const stepped = ok(receiveUpdates(r, frame(2, L1, [apart, after])));
    expect(stepped.outcome).toBe("applied");
    expect(stepped.viewChange?.apply(replicaDoc(r)).toString()).toBe("A\nb\nCz\nd!");
    expect(stepped.replica.synced?.toString()).toBe("A\nb\nCz\nd!");
    expect(stepped.replica.heldInput).toBeNull();
  });
});

describe("reset rows with held input", () => {
  /// S `a\nb\nc\nd\ne` at (L1, 1); c1/MAX-1 inserting X at 0 sent; `!` held at the end: T `Xa\nb\nc\nd\ne!`, changed on lines 1 and 5.
  function holding(): Replica {
    let r = edit(attached(numbered(loaded("a\nb\nc\nd\ne"), MAX_SEQ - 1)), { from: 0, insert: "X" });
    r = push(r);
    return local(r, { from: 10, insert: "!" }).replica;
  }
  const T = "Xa\nb\nc\nd\ne!";
  const receipt = MAX_SEQ - 2;

  it("row 8: N equals S keeps the queue and the held input", () => {
    const res = answer(holding(), snap("a\nb\nc\nd\ne", 3, L1, "gap", receipt));
    expect(res.outcome).toBe("push");
    expect(res.viewChange).toBeNull();
    expect(replicaText(res.replica)).toBe(T);
    expect(res.replica.heldInput).not.toBeNull();
    expect(seqs(res.replica)).toEqual([["c1", MAX_SEQ - 1]]);
    expect(res.replica.base).toEqual({ epoch: L1, version: 3 });
  });

  it("row 8 after a receipt empties the queue: the held input stays over N", () => {
    const res = answer(holding(), snap("Xa\nb\nc\nd\ne", 2, L1, "gap", MAX_SEQ - 1));
    expect(res.outcome).toBe("push");
    expect(queueOf(res.replica)).toEqual([]);
    expect(replicaText(res.replica)).toBe(T);
    expect(res.replica.synced?.toString()).toBe("Xa\nb\nc\nd\ne");
    expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: MAX_SEQ - 1, landedEpoch: L1 });
  });

  it("row 6: T equal to N adopts and lets the held input go", () => {
    const res = answer(holding(), snap(T, 5, L1, "gap", receipt));
    expect(res.outcome).toBe("adopted");
    expect(res.replica.heldInput).toBeNull();
    expect(replicaText(res.replica)).toBe(T);
  });

  it("row 6: a queue the receipt empties does not adopt N over held input", () => {
    const res = answer(holding(), snap("Xa\nb\nC\nd\ne", 3, L1, "gap", MAX_SEQ - 1));
    expect(res.outcome).toBe("asked");
    expect(res.replica.question?.why).toBe("conflict");
    expect(replicaText(res.replica)).toBe(T);
  });

  it("every other row asks or stops with T whole", () => {
    const cases: [string, SnapshotFrame, ResetOutcome, string | null][] = [
      ["row 1", snap("a\r\nb", 2, L1, "gap", receipt), "stopped", null],
      ["row 4", snap("z", 0, L1, "lost", "unknown"), "asked", "lost"],
      ["row 7", snap("q\nb\nc\nd\ne", 3, L1, "first", "unknown"), "asked", "unknown-outcome"],
      ["row 9", snap("a\nb\nc\nd\nz", 3, L2, "lineage", 0), "asked", "lineage"],
      ["row 10", snap("p\nq\nr\ns\nt", 3, L1, "gap", receipt), "asked", "mostly-replaced"],
      ["row 11", snap("Za\nb\nc\nd\ne", 3, L1, "gap", receipt), "asked", "conflict"],
      ["row 12", snap("a\nb\nC\nd\ne", 3, L1, "gap", receipt), "asked", "conflict"],
    ];
    for (const [row, f, outcome, why] of cases) {
      const res = answer(holding(), f);
      expect(res.outcome, row).toBe(outcome);
      expect(res.replica.question?.why ?? null, row).toBe(why);
      expect(replicaText(res.replica), row).toBe(T);
      expect(res.replica.heldInput, row).toBeNull();
      expect(serializeForRecovery(res.replica).text, row).toBe(T);
    }
  });

  it("every row that drops the numbered run over held input retires it", () => {
    const cases: [string, SnapshotFrame, ResetOutcome][] = [
      ["row 1", snap("a\r\nb", 2, L1, "gap", receipt), "stopped"],
      ["row 4", snap("z", 0, L1, "lost", "unknown"), "asked"],
      ["row 6", snap(T, 5, L1, "gap", receipt), "adopted"],
      ["row 7", snap("q\nb\nc\nd\ne", 3, L1, "first", "unknown"), "asked"],
      ["row 9", snap("a\nb\nc\nd\nz", 3, L2, "lineage", 0), "asked"],
      ["row 10", snap("p\nq\nr\ns\nt", 3, L1, "gap", receipt), "asked"],
      ["row 11", snap("Za\nb\nc\nd\ne", 3, L1, "gap", receipt), "asked"],
      ["row 12", snap("a\nb\nC\nd\ne", 3, L1, "gap", receipt), "asked"],
    ];
    for (const [row, f, outcome] of cases) {
      const res = answer(holding(), f);
      expect(res.outcome, row).toBe(outcome);
      expect(res.replica.retired, row).toEqual(new Map([["c1", MAX_SEQ - 1]]));
    }
    // Row 8 keeps the run queued, so nothing retires.
    expect(answer(holding(), snap("a\nb\nc\nd\ne", 3, L1, "gap", receipt)).replica.retired.size).toBe(0);
  });

  it("row 12 asks with input held even when numbers are left", () => {
    // The run's echo settles c1/MAX-1 and a rekey leaves the held input with c2 numbering from 1.
    let r = holding();
    r = ok(receiveUpdates(r, frame(1, L1, [echo(queueOf(r)[0])]))).replica;
    r = ok(rekey(r, "c2")).replica;
    expect([r.nextSeq, r.heldInput !== null]).toEqual([1, true]);
    // A clean merge to a text other than N, and one equal to N.
    for (const doc of ["Xa\nb\nC\nd\ne", "Xa\nb\nC\nd\ne!"]) {
      const res = answer(r, snap(doc, 3, L1, "gap", 0));
      expect(res.outcome, doc).toBe("asked");
      expect(res.replica.question?.why, doc).toBe("conflict");
      expect(replicaText(res.replica), doc).toBe(T);
      expect(res.replica.nextSeq, doc).toBe(1);
    }
  });
});

describe("holding input with no allocator to move to", () => {
  it("holds a change at the last number with nothing queued, joins later ones and numbers them once rekeyed", () => {
    const r = attached(numbered(loaded("abc"), MAX_SEQ));
    const change = ChangeSet.of({ from: 3, insert: "X" }, 3);
    expect(applyLocalTransaction(r, change).outcome).toBe("rekey");
    const held = ok(holdInput(r, change));
    expect(held.outcome).toBe("held");
    expect(replicaText(held.replica)).toBe("abcX");
    expect(held.replica.revision).toBeGreaterThan(r.revision);
    const more = ok(holdInput(held.replica, ChangeSet.of({ from: 4, insert: "Y" }, 4)));
    expect(replicaText(more.replica)).toBe("abcXY");
    const queued = ok(numberHeldInput(ok(rekey(more.replica, "c2")).replica));
    expect(queued.outcome).toBe("queued");
    expect(seqs(queued.replica)).toEqual([["c2", 1]]);
    expect(replicaText(queued.replica)).toBe("abcXY");
  });

  it("takes a change into a replica that is not live as an ordinary local edit", () => {
    const stopped = ok(stopReplica(loaded("abc"), "older-server")).replica;
    const taken = ok(holdInput(stopped, ChangeSet.of({ from: 0, insert: "Z" }, 3)));
    expect(taken.outcome).toBe("plain");
    expect(replicaText(taken.replica)).toBe("Zabc");
    expect(taken.replica.heldInput).toBeNull();
  });
});
