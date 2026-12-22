import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  applyBuiltText,
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  buildPushBatch,
  loadReplica,
  MAX_SEQ,
  noteHello,
  noteServerFrame,
  queueOf,
  receiveUpdates,
  rekey,
  replicaText,
  resolveQuestion,
  restoreFromRecovery,
  serializeForRecovery,
  stopReplica,
  type Replica,
  type ResetOutcome,
  type Step,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import { lineChange } from "./lines";
import type { Landed, ResetReason, UpdateJson, UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const L2 = "2".repeat(32);

/// A text's lines are the ones its string spells: no line holds an LF.
function spelled(t: Text): void {
  expect(t.lines).toBe(t.toString().split("\n").length);
}

/// The replica's invariants: T is S with the queue and then any held input
/// applied in order, a replica with no S holds no queue, a question stays
/// open only while T and theirs differ as text, and every text holds the
/// lines it spells.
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
  if (r.heldInput !== null) t = r.heldInput.apply(t);
  expect(t.toString()).toBe(replicaText(r));
  return r;
}

function ok<S extends { replica: Replica }>(step: S): S {
  holds(step.replica);
  return step;
}

function loaded(content: string): Replica {
  return holds(loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
  }, "c1"));
}

function frame(version: number, epoch: string, updates: UpdateJson[]): UpdatesFrame {
  return { type: "updates", version, epoch, updates };
}

function attaching(r: Replica): Replica {
  return ok(noteHello(ok(beginAttach(r)).replica, ["lineage"])).replica;
}

function live(content: string): Replica {
  return ok(applyResume(attaching(loaded(content)), frame(1, L1, []))).replica;
}

function answer(r: Replica, doc: string, version: number, reset: ResetReason, landed: Landed): Step<ResetOutcome> {
  return ok(applyReset(attaching(r), { type: "snapshot", path: "n.md", doc, version, epoch: L1, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset, landed }));
}

function typeText(r: Replica, text: string): Replica {
  return ok(applyLocalTransaction(r, lineChange(replicaText(r), text))).replica;
}

/// `r` with `next - 1` numbers given out under its allocator, every one landed in L1.
function numbered(r: Replica, next: number): Replica {
  const held = new Map(r.held);
  held.set(r.clientId, { minted: next - 1, sentUpTo: next - 1, landedUpTo: next - 1, landedEpoch: L1, inherited: false });
  return holds({ ...r, nextSeq: next, held });
}

function peer(text: string, spec: ChangeSpec, id = "p"): UpdateJson {
  return { clientID: id, changes: ChangeSet.of(spec, text.length).toJSON() };
}

function apply(text: string, entry: UpdateJson): string {
  return ChangeSet.fromJSON(entry.changes).apply(Text.of(text.split("\n"))).toString();
}

/// Row 12 over S `a\nb\nc\nd` with T `A\nb\nc\nd`, against N `a\nb\nX\nY`
/// at (L1, 3): the merge `A\nb\nX\nY` is queued as c1/2, built, replacing
/// N's first line, range 0 to 2.
function merged(): Replica {
  const res = answer(typeText(live("a\nb\nc\nd"), "A\nb\nc\nd"), "a\nb\nX\nY", 3, "gap", 0);
  expect(res.outcome).toBe("merged");
  return res.replica;
}

/// Keep mine over S `a\nb\nc\nd\ne` with T `A\nb\nC\nd\ne`, against theirs
/// `a2\nb\nc\nd\nE` at (L1, 3): T over theirs is queued as c1/2, built,
/// replacing theirs' lines 0, 2 and 4, ranges 0 to 3, 5 to 7 and 8 to 11.
function keptMine(): Replica {
  const q = answer(typeText(live("a\nb\nc\nd\ne"), "A\nb\nC\nd\ne"), "a2\nb\nc\nd\nE", 3, "gap", 0);
  expect(q.replica.question?.why).toBe("conflict");
  const res = ok(resolveQuestion(q.replica, "mine"));
  expect(res.outcome).toBe("push");
  return res.replica;
}

/// A whole text written over S `a\nb\nX\nY` at (L1, 3) after one number
/// given out: `A\nb\nX\nY` is queued as c1/2, built, as the merge's is.
function written(): Replica {
  const r = numbered(answer(live("q"), "a\nb\nX\nY", 3, "gap", 0).replica, 2);
  const res = ok(applyBuiltText(r, "A\nb\nX\nY"));
  expect(res.outcome).toBe("queued");
  return res.replica;
}

const sources = [
  { name: "a row 12 merge", make: merged, n: "a\nb\nX\nY", t: "A\nb\nX\nY", inside: 1, abuts: 2, away: 5, mapped: "A\nb\nXz\nY" },
  { name: "a whole-text write", make: written, n: "a\nb\nX\nY", t: "A\nb\nX\nY", inside: 1, abuts: 2, away: 5, mapped: "A\nb\nXz\nY" },
  { name: "Keep mine", make: keptMine, n: "a2\nb\nc\nd\nE", t: "A\nb\nC\nd\ne", inside: 1, abuts: 3, away: 4, mapped: "A\nbz\nC\nd\ne" },
];

describe.each(sources)("the update built by $name", ({ make, n, t, inside, abuts, away, mapped }) => {
  it("is queued and stored as built", () => {
    const r = make();
    expect(queueOf(r).map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 2, true]]);
    expect(serializeForRecovery(r).queue).toEqual([{ client: "c1", seq: 2, changes: lineChange(n, t).toJSON(), built: true }]);
    const back = holds(restoreFromRecovery(JSON.parse(JSON.stringify(serializeForRecovery(r))), "c2"));
    expect(queueOf(back).map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 2, true]]);
  });

  it.each([["inside", inside], ["abutting", abuts]])("asks to combine under a peer edit %s a replaced line", (_where, at) => {
    const r = make();
    const entry = peer(n, { from: at, insert: "z" });
    const res = ok(receiveUpdates(r, frame(3, L1, [entry])));
    expect(res.outcome).toBe("asked");
    expect(res.viewChange).toBeNull();
    expect(replicaText(res.replica)).toBe(t);
    expect([res.replica.base, res.replica.synced]).toEqual([null, null]);
    expect(res.replica.question).toMatchObject({ why: "combine", unknownOutcome: false, theirs: { epoch: L1, version: 4 } });
    expect(res.replica.question?.base?.toString()).toBe(n);
    expect(res.replica.question?.theirs.text.toString()).toBe(apply(n, entry));
    expect(res.replica.held).toBe(r.held);
    expect(res.replica.attachedClient).toBe("c1");
    expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toBeNull();
  });

  /// A copy of the replica restored under c2, attaching as c1.
  const restored = (): Replica => attaching(holds(restoreFromRecovery(JSON.parse(JSON.stringify(serializeForRecovery(make()))), "c2")));

  it("asks with the outcome unknown in a resume after a restore, where its id is inherited", () => {
    const back = restored();
    expect(back.attachingClient).toBe("c1");
    const entry = peer(n, { from: inside, insert: "z" });
    const res = ok(applyResume(back, frame(3, L1, [entry])));
    expect(res.outcome).toBe("asked");
    expect(res.replica.question).toMatchObject({ why: "combine", unknownOutcome: true, theirs: { epoch: L1, version: 4 } });
    expect(res.replica.question?.theirs.text.toString()).toBe(apply(n, entry));
    expect(replicaText(res.replica)).toBe(t);
    expect([res.replica.attachedClient, res.replica.attachingClient]).toEqual(["c1", null]);
  });

  it("adopts theirs when a touching peer brings it to T, live and in a restored resume", () => {
    const entry = { clientID: "p", changes: lineChange(n, t).toJSON() };
    const live = ok(receiveUpdates(make(), frame(3, L1, [entry])));
    const back = restored();
    const resumed = ok(applyResume(back, frame(3, L1, [entry])));
    for (const [res, outcome] of [[live, "applied"], [resumed, "resumed"]] as const) {
      expect(res.outcome).toBe(outcome);
      expect(res.viewChange).toBeNull();
      expect(res.replica.question).toBeNull();
      expect(replicaText(res.replica)).toBe(t);
      expect(res.replica.synced?.toString()).toBe(t);
      expect(res.replica.base).toEqual({ epoch: L1, version: 4 });
      expect(queueOf(res.replica)).toEqual([]);
      expect([res.replica.attachedClient, res.replica.attachingClient]).toEqual(["c1", null]);
      expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toBeNull();
    }
    expect(ok(applyResume(resumed.replica, frame(4, L1, []))).outcome).toBe("ignored");
  });

  it("maps under a peer edit inside a line it keeps, and is still pushed", () => {
    const r = make();
    const entry = peer(n, { from: away, insert: "z" });
    const res = ok(receiveUpdates(r, frame(3, L1, [entry])));
    expect(res.outcome).toBe("applied");
    expect(replicaText(res.replica)).toBe(mapped);
    expect(res.replica.synced?.toString()).toBe(apply(n, entry));
    const queue = queueOf(res.replica);
    expect(queue.map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 2, true]]);
    const sent = ok(buildPushBatch(res.replica, OPEN_BOUNDS));
    expect(sent.batch).toMatchObject({ version: 4, epoch: L1, updates: [{ clientID: "c1", seq: 2, changes: queue[0].changes.toJSON() }] });
    const landed = ok(receiveUpdates(sent.replica, frame(4, L1, sent.batch!.updates)));
    expect(landed.outcome).toBe("applied");
    expect(landed.replica.synced?.toString()).toBe(mapped);
  });
});

describe("a touch", () => {
  const n = "a\nb\nX\nY";
  const away = peer(n, { from: 5, insert: "z" });
  const n1 = apply(n, away);

  it("commits the entries before it, asks over S there, and gives theirs the whole frame", () => {
    const touch = peer(n1, { from: 1, insert: "q" });
    const n2 = apply(n1, touch);
    const more = peer(n2, { from: n2.length, insert: "!" });
    const r = merged();
    const res = ok(receiveUpdates(r, frame(3, L1, [away, touch, more])));
    expect(res.outcome).toBe("asked");
    expect(replicaText(res.replica)).toBe("A\nb\nXz\nY");
    expect(res.viewChange?.apply(r.state.doc).toString()).toBe("A\nb\nXz\nY");
    expect(res.replica.question?.base?.toString()).toBe(n1);
    expect(res.replica.question?.theirs).toMatchObject({ epoch: L1, version: 6 });
    expect(res.replica.question?.theirs.text.toString()).toBe(apply(n2, more));
    // Split at the touch, the frame asks the same question over the same T.
    const first = ok(receiveUpdates(r, frame(3, L1, [away]))).replica;
    const split = ok(receiveUpdates(first, frame(4, L1, [touch, more]))).replica;
    expect(replicaText(split)).toBe(replicaText(res.replica));
    expect(split.question?.base?.toString()).toBe(n1);
    expect(split.question?.theirs.text.toString()).toBe(apply(n2, more));
  });

  it("adopts theirs when later entries of the frame bring it to T", () => {
    const touch = peer(n, { from: 1, insert: "q" });
    const back = peer(apply(n, touch), { from: 0, to: 2, insert: "A" });
    const res = ok(receiveUpdates(merged(), frame(3, L1, [touch, back])));
    expect(res.outcome).toBe("applied");
    expect(res.viewChange).toBeNull();
    expect(res.replica.question).toBeNull();
    expect(res.replica.synced?.toString()).toBe("A\nb\nX\nY");
    expect(res.replica.base).toEqual({ epoch: L1, version: 5 });
    expect(queueOf(res.replica)).toEqual([]);
  });

  it("adopts theirs when T after the entries before the touch equals it, moving the view by those entries", () => {
    const r = merged();
    const res = ok(receiveUpdates(r, frame(3, L1, [away, peer(n1, { from: 0, to: 1, insert: "A" })])));
    expect(res.outcome).toBe("applied");
    expect(res.viewChange?.apply(r.state.doc).toString()).toBe("A\nb\nXz\nY");
    expect(res.replica.question).toBeNull();
    expect(replicaText(res.replica)).toBe("A\nb\nXz\nY");
    expect(res.replica.synced?.toString()).toBe("A\nb\nXz\nY");
    expect(res.replica.base).toEqual({ epoch: L1, version: 5 });
    expect(queueOf(res.replica)).toEqual([]);
  });

  it("adopts theirs and leaves the view alone when the frame ends at T as it stood before the frame", () => {
    // The touch takes back the entry before it and edits the replaced line.
    const r = merged();
    const touch = peer(n1, [{ from: 0, to: 1, insert: "A" }, { from: 5, to: 6 }]);
    const res = ok(receiveUpdates(r, frame(3, L1, [away, touch])));
    expect(res.outcome).toBe("applied");
    expect(res.viewChange).toBeNull();
    expect(res.replica.question).toBeNull();
    expect(replicaText(res.replica)).toBe("A\nb\nX\nY");
    expect(res.replica.synced?.toString()).toBe("A\nb\nX\nY");
    expect(res.replica.base).toEqual({ epoch: L1, version: 5 });
    expect(queueOf(res.replica)).toEqual([]);
    // Split at the touch, the first frame moves T, and the second finds the
    // moved T unequal to its end and asks, keeping it.
    const first = ok(receiveUpdates(r, frame(3, L1, [away]))).replica;
    expect(replicaText(first)).toBe("A\nb\nXz\nY");
    const split = ok(receiveUpdates(first, frame(4, L1, [touch])));
    expect(split.outcome).toBe("asked");
    expect(split.replica.question?.why).toBe("combine");
    expect(replicaText(split.replica)).toBe("A\nb\nXz\nY");
    expect(split.replica.question?.theirs.text.toString()).toBe("A\nb\nX\nY");
  });

  it("commits nothing, the entries before it included, when a later entry fails", () => {
    const r = merged();
    const own = { clientID: "c1", changes: queueOf(r)[0].changes.toJSON(), seq: 2 };
    const misfit = peer("x", { from: 0, insert: "y" });
    const toT = peer(n, { from: 0, to: 1, insert: "A" });
    for (const entries of [[away, peer(n1, { from: 1, insert: "q" })], [toT]]) {
      for (const bad of [own, misfit]) {
        const res = ok(receiveUpdates(r, frame(3, L1, [...entries, bad])));
        expect(res.outcome).toBe("mismatch");
        expect(res.viewChange).toBeNull();
        expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([true, true]);
        expect(res.replica.question).toBeNull();
        expect(replicaText(res.replica)).toBe("A\nb\nX\nY");
        expect(res.replica.synced).toBe(r.synced);
        expect(res.replica.base).toEqual(r.base);
        expect(res.replica.held).toBe(r.held);
        expect(queueOf(res.replica)).toEqual(queueOf(r));
      }
    }
  });

  it("takes a push-stale on theirs' epoch while asking as pacing", () => {
    const sent = ok(buildPushBatch(merged(), OPEN_BOUNDS));
    expect(sent.batch).not.toBeNull();
    const asked = ok(receiveUpdates(sent.replica, frame(3, L1, [peer(n, { from: 1, insert: "q" })]))).replica;
    expect(asked.question?.why).toBe("combine");
    const stale = ok(noteServerFrame(asked, { type: "push-stale", version: 4, epoch: L1 }));
    expect(stale.outcome).toBe("ignored");
    expect(stale.replica).toBe(asked);
    expect(ok(noteServerFrame(asked, { type: "push-stale", version: 4, epoch: L2 })).outcome).toBe("resync");
  });

  it("is judged against built updates only: a typed update behind one maps as usual", () => {
    const r = ok(applyLocalTransaction(merged(), ChangeSet.of({ from: 5, insert: "x" }, 7))).replica;
    expect(replicaText(r)).toBe("A\nb\nXx\nY");
    expect(queueOf(r).map((u) => [u.seq, u.built])).toEqual([[2, true], [3, false]]);
    const res = ok(receiveUpdates(r, frame(3, L1, [peer(n, { from: 4, insert: "z" })])));
    expect(res.outcome).toBe("applied");
    expect(replicaText(res.replica)).toBe("A\nb\nzXx\nY");
  });
});

describe("merged pushes for one line", () => {
  /// S `a[t]\nm\nb`, T appends X to the first line, and a gap at v2 where
  /// a peer appended q to the last: row 12 merges to `a[t]X\nm\nbq`.
  function mergedX(): Replica {
    const r = ok(applyLocalTransaction(loaded("a[t]\nm\nb"), ChangeSet.of({ from: 4, insert: "X" }, 8))).replica;
    const res = answer(r, "a[t]\nm\nbq", 2, "gap", 0);
    expect(res.outcome).toBe("merged");
    return res.replica;
  }

  it("ask rather than double a line another replica's merge replaced", () => {
    const theirs = { clientID: "c9", seq: 1, changes: lineChange("a[t]\nm\nbq", "a[t]Y\nm\nbq").toJSON() };
    const res = ok(receiveUpdates(mergedX(), frame(2, L1, [theirs])));
    expect(res.outcome).toBe("asked");
    expect(replicaText(res.replica)).toBe("a[t]X\nm\nbq");
    expect(res.replica.question?.theirs.text.toString()).toBe("a[t]Y\nm\nbq");
  });

  it("ask rather than move a peer's edit inside the replaced line", () => {
    const res = ok(receiveUpdates(mergedX(), frame(2, L1, [peer("a[t]\nm\nbq", { from: 2, insert: "Z" })])));
    expect(res.outcome).toBe("asked");
    expect(replicaText(res.replica)).toBe("a[t]X\nm\nbq");
    expect(res.replica.question?.theirs.text.toString()).toBe("a[Zt]\nm\nbq");
  });
});

describe("a peer line holding an LF over a built update", () => {
  // One line holding an LF counts as the lines it spells, so a peer that
  // brings theirs to T in that shape adopts as the same lines would.
  it("adopts theirs when the frame spells T", () => {
    const r = merged();
    const res = ok(receiveUpdates(r, frame(3, L1, [{ clientID: "p", changes: [[1, "A"], 6] }, { clientID: "p", changes: [[7, "A\nb\nX\nY"]] }])));
    expect(res.outcome).toBe("applied");
    expect(res.replica.question).toBeNull();
    expect(res.replica.synced?.toString()).toBe("A\nb\nX\nY");
    expect(res.replica.base).toEqual({ epoch: L1, version: 5 });
    expect(queueOf(res.replica)).toEqual([]);
  });

  it("steps a touching frame exactly as the same lines sent one per line", () => {
    const r = merged();
    const pairs: [unknown, unknown][] = [
      [[[7, "A\nb\nX\nY"]], [[7, "A", "b", "X", "Y"]]],
      [[[1, "q\nr"], 6], [[1, "q", "r"], 6]],
      [[[0, "z\n"], 7], [[0, "z", ""], 7]],
    ];
    for (const [raw, lines] of pairs) {
      const a = ok(receiveUpdates(r, frame(3, L1, [{ clientID: "p", changes: raw }])));
      const b = ok(receiveUpdates(r, frame(3, L1, [{ clientID: "p", changes: lines }])));
      expect(a.outcome).toBe(b.outcome);
      expect(a.viewChange?.toJSON()).toEqual(b.viewChange?.toJSON());
      expect(serializeForRecovery(a.replica)).toEqual(serializeForRecovery(b.replica));
    }
  });
});

describe("a whole text written over T", () => {
  it("queues exactly one built update after the queue, T taking the text", () => {
    const r = typeText(live("a\nb\nc"), "a\nb\ncX");
    const res = ok(applyBuiltText(r, "A\nb\nZ"));
    expect(res.outcome).toBe("queued");
    expect(res.viewChange).toBeNull();
    expect(replicaText(res.replica)).toBe("A\nb\nZ");
    expect(queueOf(res.replica).map((u) => [u.client, u.seq, u.built])).toEqual([["c1", 1, false], ["c1", 2, true]]);
    expect(queueOf(res.replica)[1].changes.toJSON()).toEqual(lineChange("a\nb\ncX", "A\nb\nZ").toJSON());
    expect(res.replica.nextSeq).toBe(3);
    expect(res.replica.revision).toBe(r.revision + 1);
    expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch?.updates.map((u) => u.seq)).toEqual([1, 2]);
  });

  it("takes held input into the update", () => {
    // c1/MAX-1 settled by its echo; `!` typed over its `X` held; a rekey leaves the held input to c2.
    let r = typeText(numbered(live("a\nb"), MAX_SEQ - 1), "a\nbX");
    r = ok(buildPushBatch(r, OPEN_BOUNDS)).replica;
    r = ok(applyLocalTransaction(r, ChangeSet.of({ from: 3, to: 4, insert: "!" }, 4))).replica;
    r = ok(receiveUpdates(r, frame(1, L1, [{ clientID: "c1", seq: MAX_SEQ - 1, changes: queueOf(r)[0].changes.toJSON() }]))).replica;
    r = ok(rekey(r, "c2")).replica;
    expect([r.heldInput !== null, replicaText(r)]).toEqual([true, "a\nb!"]);
    const res = ok(applyBuiltText(r, "z\nb!"));
    expect(res.outcome).toBe("queued");
    expect(res.replica.heldInput).toBeNull();
    expect(queueOf(res.replica).map((u) => [u.client, u.seq, u.built])).toEqual([["c2", 1, true]]);
    expect(queueOf(res.replica)[0].changes.apply(res.replica.synced!).toString()).toBe("z\nb!");
  });

  it("at the last number moves to a fresh id with nothing queued, and otherwise numbers nothing", () => {
    const queued = typeText(numbered(live("abc"), MAX_SEQ - 1), "abcX");
    expect(queued.nextSeq).toBe(MAX_SEQ);
    const busy = ok(applyBuiltText(queued, "zzz", "c2"));
    expect(busy.outcome).toBe("no-number");
    expect(busy.replica).toBe(queued);

    const idle = numbered(live("abc"), MAX_SEQ);
    for (const fresh of [undefined, "c1"]) {
      const res = ok(applyBuiltText(idle, "zzz", fresh));
      expect(res.outcome, fresh).toBe("no-number");
      expect(res.replica, fresh).toBe(idle);
    }
    const moved = ok(applyBuiltText(idle, "zzz", "c2"));
    expect(moved.outcome).toBe("queued");
    expect(moved.replica.clientId).toBe("c2");
    expect(queueOf(moved.replica).map((u) => [u.client, u.seq, u.built])).toEqual([["c2", 1, true]]);
    expect([moved.replica.attachingClient, moved.replica.attachedClient]).toEqual([null, null]);
    expect(moved.replica.held.get("c1")).toMatchObject({ minted: MAX_SEQ - 1, inherited: false });
  });

  it("is taken as plain text asking or stopped, and ends a question when it equals theirs", () => {
    const q = answer(typeText(live("a\nb"), "aX\nb"), "a\nB", 3, "first", "unknown").replica;
    expect(q.question).not.toBeNull();
    const plain = ok(applyBuiltText(q, "other"));
    expect(plain.outcome).toBe("plain");
    expect(replicaText(plain.replica)).toBe("other");
    expect(plain.replica.question).toBe(q.question);
    const withdrawn = ok(applyBuiltText(q, "a\nB"));
    expect(withdrawn.outcome).toBe("withdrawn");
    expect(withdrawn.replica.question).toBeNull();
    expect(withdrawn.replica.synced?.toString()).toBe("a\nB");

    const stopped = ok(stopReplica(live("a"), "moved")).replica;
    const taken = ok(applyBuiltText(stopped, "b"));
    expect([taken.outcome, replicaText(taken.replica)]).toEqual(["plain", "b"]);
  });

  it("changes nothing for T itself", () => {
    const r = typeText(live("a"), "ab");
    const res = ok(applyBuiltText(r, "ab"));
    expect(res.outcome).toBe("none");
    expect(res.replica).toBe(r);
  });
});
