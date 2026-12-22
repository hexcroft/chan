import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  applyLocalTransaction,
  applyReset,
  applyResume,
  askAgainst,
  beginAttach,
  buildPushBatch,
  loadReplica,
  noteHello,
  queueOf,
  receiveUpdates,
  replicaText,
  requestSnapshot,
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
import { sha256Hex } from "./sha256";
import type { Landed, ResetReason, SnapshotFrame, UpdateJson, UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const L2 = "2".repeat(32);
const L3 = "3".repeat(32);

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
  return ok(applyReset(attaching(r), { type: "snapshot", path: "n.md", doc, version, epoch, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset, landed }));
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
    r = ok(buildPushBatch(r, OPEN_BOUNDS)).replica;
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

describe("a peer insert whose line holds an LF", () => {
  // The wire carries an insert as a list of lines, and a peer or an older
  // server can send one line holding an LF. It counts as the lines it spells.
  const lf = (changes: unknown): UpdateJson => ({ clientID: "p", changes });

  /// Asking on `lineage`: S `A\nb`, T `A\nb\nX\nY`, theirs `A\nb\nZ` at (L2, 4).
  function askingOverZ(): Replica {
    const r = typeText(live("A\nb"), "A\nb\nX\nY").replica;
    const res = answer(r, "A\nb\nZ", 4, L2, "lineage", 0);
    expect(res.outcome).toBe("asked");
    return res.replica;
  }

  it("withdraws the question once theirs spells T", () => {
    const res = ok(receiveUpdates(askingOverZ(), frame(4, L2, [lf([4, [1, "X\nY"]])])));
    expect(res.outcome).toBe("withdrawn");
    expect(res.viewChange).toBeNull();
    expect(res.replica.question).toBeNull();
    expect(res.replica.synced?.toString()).toBe("A\nb\nX\nY");
    expect(res.replica.base).toEqual({ epoch: L2, version: 5 });
  });

  it("steps a frame exactly as the same lines sent one per line", () => {
    const cases: [Replica, number, string, unknown, unknown][] = [
      [askingOverZ(), 4, L2, [4, [1, "X\nY"]], [4, [1, "X", "Y"]]],
      [askingOverZ(), 4, L2, [4, [1, "X\nY\nW"]], [4, [1, "X", "Y", "W"]]],
      [askingOverZ(), 4, L2, [4, [1, "X", "Y\nW"]], [4, [1, "X", "Y", "W"]]],
      [live("A\nb\nZ"), 1, L1, [4, [1, "X\nY"]], [4, [1, "X", "Y"]]],
      [live("A\nb\nZ"), 1, L1, [[0, "Q\n"], 5], [[0, "Q", ""], 5]],
    ];
    for (const [r, version, epoch, raw, lines] of cases) {
      const a = ok(receiveUpdates(r, frame(version, epoch, [lf(raw)])));
      const b = ok(receiveUpdates(r, frame(version, epoch, [lf(lines)])));
      expect(a.outcome).toBe(b.outcome);
      expect(a.viewChange?.toJSON()).toEqual(b.viewChange?.toJSON());
      expect(serializeForRecovery(a.replica)).toEqual(serializeForRecovery(b.replica));
    }
  });

  it("is withdrawn on restore when a stored question's text already equals theirs", () => {
    const copy = serializeForRecovery(asking());
    const stored = JSON.parse(JSON.stringify({ ...copy, text: copy.question?.theirs.text }));
    const back = holds(restoreFromRecovery(stored, "c2"));
    expect(back.question).toBeNull();
    expect(replicaText(back)).toBe("b");
    expect(back.synced?.toString()).toBe("b");
    expect(back.base).toEqual({ epoch: L2, version: 4 });
    expect(queueOf(back)).toEqual([]);
    const res = ok(applyResume(attaching(back), frame(4, L2, [])));
    expect(res.outcome).toBe("resumed");
    expect(res.replica.question).toBeNull();
    // An unknown-outcome question with a base, stored under another id.
    const other = holds(restoreFromRecovery({
      format: 2, clientId: "c1", nextSeq: 2,
      held: { c1: { minted: 1, sentUpTo: 1, landedUpTo: 0, landedEpoch: null } },
      base: null, synced: null, token: null, queue: [], text: "aX", pendingReset: false, poisoned: false,
      question: { why: "unknown-outcome", base: "a", theirs: { epoch: L1, version: 2, text: "aX" }, unknownOutcome: true },
    }, "c2"));
    expect(other.question).toBeNull();
    expect(other.base).toEqual({ epoch: L1, version: 2 });
    expect(other.synced?.toString()).toBe("aX");
    expect(queueOf(other)).toEqual([]);
    expect(other.nextSeq).toBe(1);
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

  /// Keep mine's one queued update: T over theirs, built from the two texts.
  function pushesT(res: { replica: Replica }, theirs: string, t: string): void {
    expect(replicaText(res.replica)).toBe(t);
    expect(res.replica.synced?.toString()).toBe(theirs);
    expect(queueOf(res.replica).map((u) => [u.changes.toJSON(), u.built])).toEqual([[lineChange(theirs, t).toJSON(), true]]);
  }

  it("puts T over theirs with or without a base", () => {
    const lost = refreshed("lost");
    expect(lost.question?.base).toBeNull();
    const gap = refreshed("gap");
    expect(gap.question?.base?.toString()).toBe("A\nx\nb");
    for (const [r, epoch] of [[lost, L3], [gap, L2]] as const) {
      const res = ok(resolveQuestion(r, "mine"));
      expect(res).toMatchObject({ outcome: "push", viewChange: null, notChosen: "a\nx\nb" });
      expect(res.replica.base?.epoch).toBe(epoch);
      pushesT(res, "a\nx\nb", "A\nx\nB");
    }
  });

  it("puts T over theirs where the two conflict, changes only theirs made included", () => {
    const r = typeText(live("a\nb\nc\nd\ne"), "A\nb\nC\nd\ne").replica;
    const q = answer(r, "a2\nb\nc\nd\nE", 3, L1, "gap", 0);
    expect(q.replica.question?.why).toBe("conflict");
    const res = ok(resolveQuestion(q.replica, "mine"));
    expect(res).toMatchObject({ outcome: "push", viewChange: null, notChosen: "a2\nb\nc\nd\nE" });
    pushesT(res, "a2\nb\nc\nd\nE", "A\nb\nC\nd\ne");
    expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toEqual({
      type: "push", version: 3, epoch: L1,
      updates: [{ clientID: "c1", seq: 2, changes: lineChange("a2\nb\nc\nd\nE", "A\nb\nC\nd\ne").toJSON() }],
    });
  });

  it("keeps a line T never touched where a merge would split the server's edit", () => {
    const r = edit(live("X\n\na"), { from: 4, insert: "m" }).replica;
    const q = answer(r, "\nqX\na", 5, L1, "gap", 0);
    expect(q.outcome).toBe("asked");
    const res = ok(resolveQuestion(q.replica, "mine"));
    expect(res).toMatchObject({ outcome: "push", notChosen: "\nqX\na" });
    pushesT(res, "\nqX\na", "X\n\nam");
  });

  it("pushes T once when its edit already landed, never doubling it", () => {
    let r = typeText(live("a\nb\nc"), "aX\nb\nc").replica;
    r = ok(buildPushBatch(r, OPEN_BOUNDS)).replica;
    const q = answer(r, "aX\nb\nC", 3, L1, "gap", "unknown");
    expect(q.replica.question?.why).toBe("unknown-outcome");
    const res = ok(resolveQuestion(q.replica, "mine"));
    expect(res).toMatchObject({ outcome: "push", notChosen: "aX\nb\nC" });
    pushesT(res, "aX\nb\nC", "aX\nb\nc");
  });

  it("pushes T once after a crash whose lost page landed the edit", () => {
    const lost = edit(live("\na"), { from: 2, insert: "X" }).replica;
    const back = holds(restoreFromRecovery(serializeForRecovery(lost), "c2"));
    // The lost page landed c1/1 to 3 (`P\naX\n`); 3 is above what the copy minted.
    const q = answer(back, "P\naX\n", 4, L1, "gap", 3);
    expect(q.replica.question?.why).toBe("unknown-outcome");
    const res = ok(resolveQuestion(q.replica, "mine"));
    pushesT(res, "P\naX\n", "\naX");
    const again = ok(applyResume(attaching(res.replica), frame(4, L1, [])));
    expect(ok(buildPushBatch(again.replica, OPEN_BOUNDS)).batch?.updates).toEqual([
      { clientID: "c2", seq: 1, changes: lineChange("P\naX\n", "\naX").toJSON() },
    ]);
  });

  it("adopts theirs with nothing queued when T already equals it", () => {
    // No operation leaves a question whose texts agree, a restore included,
    // but a replica is data and can hold one.
    const r = asking();
    const q = r.question!;
    const res = ok(resolveQuestion({ ...r, question: { ...q, theirs: { ...q.theirs, text: r.state.doc } } }, "mine"));
    expect(res).toMatchObject({ outcome: "adopted", viewChange: null, notChosen: "aX" });
    expect(res.replica.base).toEqual({ epoch: L2, version: 4 });
    expect(queueOf(res.replica)).toEqual([]);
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
    expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toMatchObject({ version: 3, epoch: L1, updates: [{ clientID: "c2", seq: 1 }] });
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

describe("an answer to the question shown", () => {
  it("is ignored once the question has been refreshed, and applies to the question as it stands", () => {
    const r = asking();
    const shown = r.question!;
    const refreshed = ok(receiveUpdates(r, frame(4, L2, [peer(1, { from: 1, insert: "c" })])));
    expect(refreshed.outcome).toBe("refreshed");
    const now = refreshed.replica;
    expect(now.question).not.toBe(shown);
    for (const choice of ["mine", "theirs"] as const) {
      const res = ok(resolveQuestion(now, choice, undefined, shown));
      expect(res, choice).toMatchObject({ outcome: "ignored", viewChange: null, notChosen: null });
      expect(res.replica, choice).toBe(now);
    }
    const kept = ok(resolveQuestion(now, "mine", undefined, now.question!));
    expect(kept).toMatchObject({ outcome: "push", notChosen: "bc" });
    expect(ok(resolveQuestion(now, "theirs")).outcome).toBe("adopted");
  });

  it("is ignored once the question has ended, and still once another question is open", () => {
    const r = asking();
    const shown = r.question!;
    const ended = ok(resolveQuestion(r, "theirs", undefined, shown)).replica;
    expect(ended.question).toBeNull();
    expect(ok(resolveQuestion(ended, "mine", undefined, shown))).toMatchObject({ outcome: "ignored", replica: ended });
    // An edit, then another lineage with another text: a new question, which the old answer must not settle.
    const reopened = answer(edit(ended, { from: 1, insert: "Y" }).replica, "c", 6, L3, "lineage", 0).replica;
    expect(reopened.question?.why).toBe("lineage");
    for (const choice of ["mine", "theirs"] as const) {
      expect(ok(resolveQuestion(reopened, choice, undefined, shown)), choice).toMatchObject({ outcome: "ignored", replica: reopened, notChosen: null });
    }
    expect(ok(resolveQuestion(reopened, "theirs", undefined, reopened.question!)).outcome).toBe("adopted");
  });
});

describe("a verification answer of another text", () => {
  /// A load of `content`, the text the page just wrote, under a fresh id, attaching to verify it.
  function verifying(content: string): Replica {
    return attaching(holds(loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content,
      authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
    }, "f1")));
  }

  function snapshot(doc: string, version = 2): SnapshotFrame {
    return { type: "snapshot", path: "n.md", doc, version, epoch: L1, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset: "gap", landed: 0 };
  }

  it("asks with no base and keeps T over an empty queue, where the reset table would adopt theirs", () => {
    const r = verifying("mine");
    const res = ok(askAgainst(r, snapshot("theirs"), "mine"));
    expect(res.outcome).toBe("asked");
    expect(res.viewChange).toBeNull();
    expect(res.replica.question).toMatchObject({ why: "no-base", base: null, unknownOutcome: false, theirs: { epoch: L1, version: 2 } });
    expect(res.replica.question?.theirs.text.toString()).toBe("theirs");
    expect(replicaText(res.replica)).toBe("mine");
    expect(queueOf(res.replica)).toEqual([]);
    expect([res.replica.attachingClient, res.replica.attachedClient]).toEqual([null, "f1"]);
    expect(replicaText(ok(applyReset(r, snapshot("theirs"))).replica)).toBe("theirs");
  });

  it("asks over an empty T, and Keep mine publishes it over theirs as one built update", () => {
    const res = ok(askAgainst(verifying(""), snapshot("x\ny"), ""));
    expect(res.outcome).toBe("asked");
    expect(replicaText(res.replica)).toBe("");
    const kept = ok(resolveQuestion(res.replica, "mine"));
    expect(kept.outcome).toBe("push");
    expect(replicaText(kept.replica)).toBe("");
    expect(kept.replica.synced?.toString()).toBe("x\ny");
    expect(queueOf(kept.replica).map((u) => [u.client, u.seq, u.built])).toEqual([["f1", 1, true]]);
    expect(ok(buildPushBatch(kept.replica, OPEN_BOUNDS)).batch?.updates).toEqual([
      { clientID: "f1", seq: 1, changes: lineChange("x\ny", "").toJSON() },
    ]);
  });

  it("keeps edits made before the answer in T and retires their numbers", () => {
    const r = edit(verifying("mine"), { from: 4, insert: "!" }).replica;
    const res = ok(askAgainst(r, snapshot("theirs"), "mine"));
    expect(res.outcome).toBe("asked");
    expect(replicaText(res.replica)).toBe("mine!");
    expect(res.replica.retired).toEqual(new Map([["f1", 1]]));
    expect(res.replica.question?.unknownOutcome).toBe(false);
  });

  it("says an edit may have landed for a poisoned history, a question already unsure or a number a push may have carried, never for a snapshot only requested", () => {
    const r = edit(verifying("mine"), { from: 4, insert: "!" }).replica;
    const requested = ok(askAgainst(ok(requestSnapshot(r)).replica, snapshot("theirs"), "mine"));
    expect(requested.replica).toMatchObject({ pendingReset: false, question: { unknownOutcome: false } });
    const poisoned = ok(askAgainst({ ...r, pendingReset: true, poisoned: true }, snapshot("theirs"), "mine"));
    expect(poisoned.replica).toMatchObject({ pendingReset: false, poisoned: false, question: { unknownOutcome: true } });
    const sent = ok(askAgainst({ ...r, held: new Map([["f1", { ...r.held.get("f1")!, sentUpTo: 1 }]]) }, snapshot("theirs"), "mine"));
    expect(sent.replica.question?.unknownOutcome).toBe(true);
    // A frame that cannot be the log while asking makes the question unsure and requests a snapshot, poisoning nothing.
    const mismatched = ok(receiveUpdates(asking(), frame(4, L2, [{ clientID: "c1", changes: ChangeSet.of({ from: 0, insert: "q" }, 1).toJSON() }])));
    expect(mismatched.replica).toMatchObject({ pendingReset: true, poisoned: false, question: { unknownOutcome: true } });
    const unsure = ok(askAgainst(attaching(mismatched.replica), snapshot("theirs"), "mine"));
    expect(unsure.replica.question).toMatchObject({ why: "no-base", unknownOutcome: true });
  });

  it("adopts a snapshot T already equals, with nothing to ask", () => {
    const r = typeText(verifying("mine"), "theirs").replica;
    const res = ok(askAgainst(r, snapshot("theirs", 5), "mine"));
    expect(res.outcome).toBe("adopted");
    expect(res.replica.question).toBeNull();
    expect(res.replica.base).toEqual({ epoch: L1, version: 5 });
    expect(queueOf(res.replica)).toEqual([]);
    expect(res.replica.retired).toEqual(new Map([["f1", 1]]));
  });

  it("leaves a snapshot of the expected text to the reset table", () => {
    const r = verifying("mine");
    const res = ok(askAgainst(r, snapshot("mine"), "mine"));
    expect(res.outcome).toBe("ignored");
    expect(res.replica).toBe(r);
  });

  it("stops on a carriage return or an unsafe version, and takes nothing malformed, unasked or stopped", () => {
    const r = verifying("mine");
    const crlf = ok(askAgainst(r, snapshot("a\r\nb"), "mine"));
    expect([crlf.outcome, crlf.replica.stopped, replicaText(crlf.replica)]).toEqual(["stopped", "crlf", "mine"]);
    const unsafe = ok(askAgainst(r, snapshot("theirs", Number.MAX_SAFE_INTEGER + 2), "mine"));
    expect([unsafe.outcome, unsafe.replica.stopped]).toEqual(["stopped", "version-overflow"]);
    const malformed = ok(askAgainst(r, { ...snapshot("theirs"), reset: undefined } as unknown as SnapshotFrame, "mine"));
    expect([malformed.outcome, malformed.replica]).toEqual(["resync", r]);
    const answered = ok(applyResume(r, frame(1, L1, []))).replica;
    expect(ok(askAgainst(answered, snapshot("theirs"), "mine"))).toMatchObject({ outcome: "resync", replica: answered });
    const idle = holds(loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: "mine",
      authorityEpoch: L1, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
    }, "f1"));
    expect(ok(askAgainst(idle, snapshot("theirs"), "mine"))).toMatchObject({ outcome: "ignored", replica: idle });
    const stopped = ok(stopReplica(r, "moved")).replica;
    expect(ok(askAgainst(stopped, snapshot("theirs"), "mine"))).toMatchObject({ outcome: "ignored", replica: stopped });
  });
});
