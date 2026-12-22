import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  actingIds,
  applyBuiltText,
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
  noteDetached,
  noteHello,
  numberHeldInput,
  queueOf,
  receiveUpdates,
  rekey,
  replicaText,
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
import { lineChange } from "./lines";
import type { Landed, ResetReason, SnapshotFrame, UpdateJson, UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const L2 = "2".repeat(32);

/// A text's lines are the ones its string spells: no line holds an LF.
function spelled(t: Text): void {
  expect(t.lines).toBe(t.toString().split("\n").length);
}

/// The replica's invariants: T is S with the queue and then any held input applied, a replica with no S holds no queue or input, and the allocator's next number is one past its last.
function holds(r: Replica): Replica {
  spelled(r.state.doc);
  expect(r.nextSeq).toBe(r.held.get(r.clientId)!.minted + 1);
  const queue = queueOf(r);
  if (r.synced === null) {
    expect(queue).toEqual([]);
    expect(r.heldInput).toBeNull();
    return r;
  }
  spelled(r.synced);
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

function loaded(content: string, id = "c1"): Replica {
  return holds(loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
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

function live(content: string, id = "c1"): Replica {
  return attached(loaded(content, id));
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return ok(applyLocalTransaction(r, ChangeSet.of(spec, replicaText(r).length))).replica;
}

/// Replaces the whole of T: a convenient way to reach a given text.
function typeText(r: Replica, text: string): Replica {
  return ok(applyLocalTransaction(r, lineChange(replicaText(r), text))).replica;
}

function push(r: Replica): Replica {
  const sent = ok(buildPushBatch(r, OPEN_BOUNDS));
  expect(sent.batch).not.toBeNull();
  return sent.replica;
}

function echo(u: QueuedUpdate): UpdateJson {
  return { clientID: u.client, changes: u.changes.toJSON(), seq: u.seq };
}

function peer(len: number, spec: ChangeSpec): UpdateJson {
  return { clientID: "p", changes: ChangeSet.of(spec, len).toJSON() };
}

function answer(r: Replica, f: SnapshotFrame): Step<ResetOutcome> {
  return ok(applyReset(attaching(r), f));
}

function seqs(r: Replica): [string, number][] {
  return queueOf(r).map((u) => [u.client, u.seq]);
}

/// A lost page's copy: S `a\nb\nc\nd` at (L1, 1) with c1/1 replacing line 1 by `A`, restored under `fresh`.
function restoredA(fresh = "c2"): Replica {
  const lost = edit(live("a\nb\nc\nd"), { from: 0, to: 1, insert: "A" });
  return holds(restoreFromRecovery(serializeForRecovery(lost), fresh));
}

describe("numbers dropped unconfirmed retire", () => {
  it("at an ask, sent or not, through each id's highest", () => {
    // c1/1 sent and c1/2 not; a lineage answer with another text asks.
    let r = push(edit(live("a\nb"), { from: 1, insert: "X" }));
    r = edit(r, { from: 4, insert: "Y" });
    const res = answer(r, snap("a\nB", 2, L2, "lineage", 0));
    expect(res.outcome).toBe("asked");
    expect(res.replica.retired).toEqual(new Map([["c1", 2]]));
    expect(replicaText(res.replica)).toBe("aX\nbY");
  });

  it("only past what a receipt confirms", () => {
    // The lost page's c1/1 lands by the receipt; c2/1 replaces line 2 by `B` and conflicts with N.
    const r = edit(restoredA(), { from: 2, to: 3, insert: "B" });
    expect(seqs(r)).toEqual([["c1", 1], ["c2", 1]]);
    const res = answer(r, snap("A\nZ\nc\nd", 3, L1, "gap", 1));
    expect(res.outcome).toBe("asked");
    expect(res.replica.question?.why).toBe("conflict");
    expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: 1, landedEpoch: L1 });
    expect(res.replica.retired).toEqual(new Map([["c2", 1]]));
  });

  it("nowhere when a receipt confirms the whole queue", () => {
    const r = push(edit(live("a\nb"), { from: 1, insert: "X" }));
    const res = answer(r, snap("aX\nbZ", 3, L1, "gap", 1));
    expect(res.outcome).toBe("adopted");
    expect(res.replica.retired.size).toBe(0);
  });

  it("nowhere a receipt in another lineage confirms when T equals N", () => {
    const r = push(edit(live("a"), { from: 1, insert: "X" }));
    const res = answer(r, snap("aX", 4, L2, "lineage", 1));
    expect(res.outcome).toBe("adopted");
    expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: 1, landedEpoch: L2 });
    expect(res.replica.retired.size).toBe(0);
    // Past the receipt, the run still retires.
    const more = answer(edit(r, { from: 2, insert: "Y" }), snap("aXY", 4, L2, "lineage", 1));
    expect(more.outcome).toBe("adopted");
    expect(more.replica.retired).toEqual(new Map([["c1", 2]]));
  });

  it("at an adopt over a queue: T equal to N, or a lost answer", () => {
    const r = push(edit(live("a"), { from: 1, insert: "X" }));
    for (const f of [snap("aX", 3, L1, "gap", "unknown"), snap("aX", 0, L1, "lost", "unknown"), snap("z", 0, L1, "lost", "unknown")]) {
      const res = answer(r, f);
      expect(res.outcome, f.doc).toBe(f.doc === "z" ? "asked" : "adopted");
      expect(queueOf(res.replica), f.doc).toEqual([]);
      expect(res.replica.retired, f.doc).toEqual(new Map([["c1", 1]]));
    }
  });

  it("at a merge's rebuild, under the numbers the merged update takes after them", () => {
    let r = typeText(live("a\nb\nc\nd"), "A\nb\nc\nd");
    r = typeText(r, "A\nb\nc\nd\ne");
    const res = answer(r, snap("a\nb\nC\nd", 3, L1, "gap", 0));
    expect(res.outcome).toBe("merged");
    expect(seqs(res.replica)).toEqual([["c1", 3]]);
    expect(res.replica.retired).toEqual(new Map([["c1", 2]]));
  });

  it("at a touch that asks", () => {
    // A clean merge queues c1/2 built over N, replacing line 1; a peer then rewrites line 1.
    const merged = answer(typeText(live("a\nb\nc\nd"), "A\nb\nc\nd"), snap("a\nb\nC\nd", 3, L1, "gap", 0)).replica;
    expect(merged.retired).toEqual(new Map([["c1", 1]]));
    const res = ok(receiveUpdates(merged, frame(3, L1, [peer(7, { from: 0, to: 1, insert: "x" })])));
    expect(res.outcome).toBe("asked");
    expect(res.replica.question?.why).toBe("combine");
    expect(res.replica.retired).toEqual(new Map([["c1", 2]]));
    // A touch that brings theirs to T adopts it, and the built run still retires.
    const same = ok(receiveUpdates(merged, frame(3, L1, [{ clientID: "p", changes: lineChange("a\nb\nC\nd", "A\nb\nC\nd").toJSON() }])));
    expect([same.outcome, same.replica.question]).toEqual(["applied", null]);
    expect(same.replica.retired).toEqual(new Map([["c1", 2]]));
  });

  it("at a touch, only what is still queued after the frame's echoes", () => {
    // The lost page's c1/1 adds `X` to line 3; c2/1 is built, replacing line 1; the frame echoes c1/1 and then rewrites line 1.
    const lost = edit(live("a\nb\nc"), { from: 5, insert: "X" });
    const built = ok(applyBuiltText(attached(holds(restoreFromRecovery(serializeForRecovery(lost), "c2"))), "A\nb\ncX"));
    const r = built.replica;
    expect(seqs(r)).toEqual([["c1", 1], ["c2", 1]]);
    const res = ok(receiveUpdates(r, frame(1, L1, [echo(queueOf(r)[0]), peer(6, { from: 0, to: 1, insert: "q" })])));
    expect(res.outcome).toBe("asked");
    expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: 1 });
    expect(res.replica.retired).toEqual(new Map([["c2", 1]]));
  });

  it("at a stop, from a call or a carriage return in an answer", () => {
    const r = edit(push(edit(live("a"), { from: 1, insert: "X" })), { from: 2, insert: "Y" });
    const stopped = ok(stopReplica(r, "moved"));
    expect(stopped.replica.retired).toEqual(new Map([["c1", 2]]));
    expect(replicaText(stopped.replica)).toBe("aXY");
    const crlf = answer(r, snap("a\r\nb", 3, L1, "gap", 1));
    expect(crlf.outcome).toBe("stopped");
    expect(crlf.replica.retired).toEqual(new Map([["c1", 2]]));
  });

  it("never once an echo has confirmed them", () => {
    let r = push(edit(live("a"), { from: 1, insert: "X" }));
    r = ok(receiveUpdates(r, frame(1, L1, [echo(queueOf(r)[0])]))).replica;
    expect(queueOf(r)).toEqual([]);
    expect(ok(stopReplica(r, "moved")).replica.retired.size).toBe(0);
  });
});

describe("rekey with lost ids", () => {
  it("moves a lost allocator with its run queued, inheriting it at every number it gave out", () => {
    let r = push(edit(live("a"), { from: 1, insert: "X" }));
    r = edit(r, { from: 2, insert: "Y" });
    expect(r.held.get("c1")).toMatchObject({ minted: 2, sentUpTo: 1 });
    const res = ok(rekey(r, "c2", ["c1"]));
    expect(res.outcome).toBe("rekeyed");
    expect(res.viewChange).toBeNull();
    const k = res.replica;
    expect(k.clientId).toBe("c2");
    expect(k.nextSeq).toBe(1);
    expect(k.held.get("c1")).toEqual({ minted: 2, sentUpTo: 2, landedUpTo: 0, landedEpoch: null, inherited: true });
    expect(k.held.get("c2")).toEqual({ minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: null, inherited: false });
    expect(seqs(k)).toEqual([["c1", 1], ["c1", 2]]);
    expect(replicaText(k)).toBe("aXY");
    expect([k.attachingClient, k.attachedClient]).toEqual([null, null]);
    expect(k.revision).toBe(r.revision + 1);
    // New edits number under the fresh id behind the inherited run, which still attaches first.
    const next = edit(k, { from: 3, insert: "Z" });
    expect(seqs(next)).toEqual([["c1", 1], ["c1", 2], ["c2", 1]]);
    expect(ok(beginAttach(next)).query.client).toBe("c1");
  });

  it("after held input is numbered under the lost allocator, counts that number as sent too", () => {
    const r = numbered(live("abc"), 5);
    const held = ok(holdInput(r, ChangeSet.of({ from: 3, insert: "!" }, 3))).replica;
    const queued = ok(numberHeldInput(held)).replica;
    expect(seqs(queued)).toEqual([["c1", 5]]);
    const k = ok(rekey(queued, "c2", ["c1"])).replica;
    expect(k.held.get("c1")).toMatchObject({ minted: 5, sentUpTo: 5, inherited: true });
    expect(seqs(k)).toEqual([["c1", 5]]);
    expect(replicaText(k)).toBe("abc!");
  });

  it("marks every lost id it holds and passes over one it does not", () => {
    const r = edit(restoredA(), { from: 2, to: 3, insert: "B" });
    const k = ok(rekey(r, "c3", ["c2", "c1", "zz"])).replica;
    expect(k.clientId).toBe("c3");
    expect(k.held.get("c2")).toMatchObject({ minted: 1, sentUpTo: 1, inherited: true });
    expect(k.held.get("c1")).toMatchObject({ minted: 1, sentUpTo: 1, inherited: true });
    expect(k.held.has("zz")).toBe(false);
    expect(seqs(k)).toEqual([["c1", 1], ["c2", 1]]);
  });

  it("leaves an allocator that is not lost waiting for its run, and refuses an id already held", () => {
    const r = edit(live("a"), { from: 1, insert: "X" });
    for (const [fresh, lost] of [["c2", ["c9"]], ["c2", []], ["c1", ["c1"]]] as const) {
      const res = ok(rekey(r, fresh, lost));
      expect(res.outcome, `${fresh} ${lost.join()}`).toBe("ignored");
      expect(res.replica).toBe(r);
    }
  });
});

describe("a restore with lineage", () => {
  /// c1/1 and c1/2 queued over S `a`.
  function lostCopy() {
    return serializeForRecovery(edit(edit(live("a"), { from: 1, insert: "X" }), { from: 2, insert: "Y" }));
  }

  it("retires each entry above its id's queued numbers, unproved", () => {
    const back = holds(restoreFromRecovery(lostCopy(), "c2", [{ id: "c1", upTo: 5 }, { id: "c0", upTo: 3 }]));
    expect(back.retired).toEqual(new Map([["c1", 5], ["c0", 3]]));
    expect(seqs(back)).toEqual([["c1", 1], ["c1", 2]]);
    expect(unprovedRetirements(back)).toEqual([{ id: "c0", upTo: 3 }, { id: "c1", upTo: 5 }]);
  });

  it("retires nothing an entry's queued numbers already cover", () => {
    expect(holds(restoreFromRecovery(lostCopy(), "c2", [{ id: "c1", upTo: 2 }, { id: "c1", upTo: 1 }])).retired.size).toBe(0);
    expect(holds(restoreFromRecovery(lostCopy(), "c2")).retired.size).toBe(0);
  });

  it("retires every entry of a copy that holds only its text", () => {
    const asking = answer(edit(live("a\nb"), { from: 1, insert: "X" }), snap("a\nB", 2, L2, "lineage", 0)).replica;
    const copy = serializeForRecovery(asking);
    expect(copy.queue).toEqual([]);
    const back = holds(restoreFromRecovery(copy, "c2", [{ id: "c1", upTo: 1 }]));
    expect(back.synced).toBeNull();
    expect(back.retired).toEqual(new Map([["c1", 1]]));
  });

  it("keeps each id's highest retirement when a lower number of it is dropped later, and every other id's beside it", () => {
    const back = holds(restoreFromRecovery(lostCopy(), "c2", [{ id: "c1", upTo: 5 }, { id: "c0", upTo: 3 }]));
    const asked = answer(back, snap("z", 4, L2, "lineage", 0));
    expect([asked.outcome, seqs(asked.replica)]).toEqual(["asked", []]);
    expect([...asked.replica.retired].sort()).toEqual([["c0", 3], ["c1", 5]]);
    expect(lineageOf(asked.replica)).toEqual([{ id: "c0", upTo: 3 }, { id: "c1", upTo: 5 }]);
    // A run retired for the first time joins the retirements other ids already have.
    const other = holds(restoreFromRecovery(lostCopy(), "c2", [{ id: "c0", upTo: 3 }]));
    expect([...answer(other, snap("z", 4, L2, "lineage", 0)).replica.retired].sort()).toEqual([["c0", 3], ["c1", 2]]);
  });

  it("passes over an entry that is no number the wire carries", () => {
    const bad = [0, -1, 1.5, MAX_SEQ + 1, Number.NaN, "7" as unknown as number].map((upTo) => ({ id: "c1", upTo }));
    expect(holds(restoreFromRecovery(lostCopy(), "c2", bad)).retired.size).toBe(0);
  });
});

describe("proving retirements", () => {
  /// Both ids of a restored queue retired by a lost answer: c1/1 and c2/1.
  function bothRetired(): Replica {
    const r = edit(restoredA(), { from: 2, to: 3, insert: "B" });
    const res = answer(r, snap("z", 0, L1, "lost", "unknown"));
    expect(res.outcome).toBe("asked");
    return res.replica;
  }

  it("lists each unproved retirement by id, and a proof marks it without leaving lineage", () => {
    const r = bothRetired();
    expect(unprovedRetirements(r)).toEqual([{ id: "c1", upTo: 1 }, { id: "c2", upTo: 1 }]);
    const marked = ok(markRetirementSpent(r, { id: "c2", upTo: 1 }));
    expect(marked.outcome).toBe("marked");
    expect(marked.viewChange).toBeNull();
    expect(marked.replica.revision).toBe(r.revision + 1);
    expect(unprovedRetirements(marked.replica)).toEqual([{ id: "c1", upTo: 1 }]);
    expect(marked.replica.retired).toEqual(r.retired);
    expect(lineageOf(marked.replica)).toEqual(lineageOf(r));
    expect(lineageOf(r)).toEqual([{ id: "c1", upTo: 1 }, { id: "c2", upTo: 1 }]);
    const both = ok(markRetirementSpent(marked.replica, { id: "c1", upTo: 1 })).replica;
    expect(unprovedRetirements(both)).toEqual([]);
  });

  it("ignores a proof that covers nothing unproved", () => {
    const r = bothRetired();
    const c2 = ok(markRetirementSpent(r, { id: "c2", upTo: 1 })).replica;
    for (const s of [{ id: "c2", upTo: 1 }, { id: "c9", upTo: 5 }, { id: "c1", upTo: 0 }, { id: "c1", upTo: -1 }, { id: "c1", upTo: 1.5 }]) {
      const res = ok(markRetirementSpent(c2, s));
      expect(res.outcome, JSON.stringify(s)).toBe("ignored");
      expect(res.replica).toBe(c2);
    }
  });

  it("proves part of a retirement through a lower bound, and the rest later", () => {
    const r = holds(restoreFromRecovery(serializeForRecovery(live("a")), "c2", [{ id: "c1", upTo: 5 }]));
    const part = ok(markRetirementSpent(r, { id: "c1", upTo: 3 }));
    expect(part.outcome).toBe("marked");
    expect(unprovedRetirements(part.replica)).toEqual([{ id: "c1", upTo: 5 }]);
    expect(ok(markRetirementSpent(part.replica, { id: "c1", upTo: 2 })).outcome).toBe("ignored");
    expect(unprovedRetirements(ok(markRetirementSpent(part.replica, { id: "c1", upTo: 5 })).replica)).toEqual([]);
  });
});

describe("lineage", () => {
  it("is empty for a load that has numbered nothing", () => {
    expect(lineageOf(live("a"))).toEqual([]);
    expect(lineageOf(ok(stopReplica(loaded("a"), "moved")).replica)).toEqual([]);
  });

  it("names per id, sorted, the most of its queued numbers, retirements and the allocator's minted numbers", () => {
    // Restored under b0: c1/1 inherited, b0/1 queued and a9 retired up to 7.
    const lost = edit(live("a\nb"), { from: 0, insert: "x" });
    let r = holds(restoreFromRecovery(serializeForRecovery(lost), "b0", [{ id: "a9", upTo: 7 }]));
    r = edit(r, { from: 4, insert: "y" });
    expect(lineageOf(r)).toEqual([{ id: "a9", upTo: 7 }, { id: "b0", upTo: 1 }, { id: "c1", upTo: 1 }]);
    // The allocator's numbers count once its run has settled.
    const settled = numbered(live("a"), 4);
    expect(lineageOf(settled)).toEqual([{ id: "c1", upTo: 3 }]);
  });

  it("counts the number held input will take, never past the last the allocator can give", () => {
    const below = ok(holdInput(numbered(live("abc"), 5), ChangeSet.of({ from: 0, insert: "!" }, 3))).replica;
    expect(lineageOf(below)).toEqual([{ id: "c1", upTo: 5 }]);
    let last = edit(numbered(live("abc"), MAX_SEQ - 1), { from: 0, insert: "X" });
    last = ok(applyLocalTransaction(last, ChangeSet.of({ from: 4, insert: "Y" }, 4))).replica;
    expect(last.heldInput).not.toBeNull();
    expect(lineageOf(last)).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }]);
  });
});

describe("acting ids", () => {
  it("are the allocator and every id with a queued run", () => {
    expect([...actingIds(live("a"))]).toEqual(["c1"]);
    expect(new Set(actingIds(edit(restoredA(), { from: 2, insert: "!" })))).toEqual(new Set(["c1", "c2"]));
  });

  it("keep an id while its retirement is unproved", () => {
    const r = holds(restoreFromRecovery(serializeForRecovery(live("a")), "c2", [{ id: "a9", upTo: 7 }]));
    expect(new Set(actingIds(r))).toEqual(new Set(["c2", "a9"]));
    expect([...actingIds(ok(markRetirementSpent(r, { id: "a9", upTo: 7 })).replica)]).toEqual(["c2"]);
  });

  it("keep the id an attach stands or is pending under", () => {
    const r = restoredA();
    const pending = ok(beginAttach(r)).replica;
    expect(pending.attachingClient).toBe("c1");
    expect(actingIds({ ...live("a"), attachingClient: "zz", attachedClient: null }).has("zz")).toBe(true);
    const at = attached(r);
    const settled = ok(receiveUpdates(at, frame(1, L1, [echo(queueOf(at)[0])]))).replica;
    expect(queueOf(settled)).toEqual([]);
    expect(settled.attachedClient).toBe("c1");
    expect(new Set(actingIds(settled))).toEqual(new Set(["c1", "c2"]));
    expect([...actingIds(ok(noteDetached(settled)).replica)]).toEqual(["c2"]);
  });
});
