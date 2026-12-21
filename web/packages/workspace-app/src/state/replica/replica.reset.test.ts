import { describe, expect, it } from "vitest";
import { ChangeSet, Text, type ChangeSpec } from "@codemirror/state";
import {
  applyLocalTransaction,
  applyReset,
  applyResume,
  beginAttach,
  buildPushBatch,
  loadReplica,
  noteError,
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
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import { lineChange } from "./lines";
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

function loaded(content: string, base: { epoch: string; version: number } | null = { epoch: L1, version: 1 }, id = "c1"): Replica {
  return holds(loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: base?.epoch ?? null, authorityVersion: base?.version ?? null, mtimeNs: "100", maxEditableBytes: 2097152,
  }, id));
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

function live(content: string, version = 1, id = "c1"): Replica {
  const r = attaching(loaded(content, { epoch: L1, version }, id));
  return ok(applyResume(r, frame(version, L1, []))).replica;
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return ok(applyLocalTransaction(r, ChangeSet.of(spec, r.state.doc.length))).replica;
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

/// Pushes the head run and takes its echo, raising the watermark.
function confirm(r: Replica): Replica {
  const sent = push(r);
  const run = queueOf(sent).filter((u) => u.client === queueOf(sent)[0].client);
  const echo = run.map((u) => ({ clientID: u.client, changes: u.changes.toJSON(), seq: u.seq }));
  return ok(receiveUpdates(sent, frame(sent.base!.version, sent.base!.epoch, echo))).replica;
}

/// Attaches and answers with a snapshot.
function answer(r: Replica, doc: string, version: number, epoch: string, reset: ResetReason, landed: Landed): Step<ResetOutcome> {
  return ok(applyReset(attaching(r), snap(doc, version, epoch, reset, landed)));
}

describe("reset table", () => {
  it("row 0: a stopped replica ignores every snapshot, malformed or not", () => {
    const r = ok(noteHello(edit(loaded("a"), { from: 1, insert: "X" }), undefined)).replica;
    const old = { type: "snapshot", path: "n.md", doc: "b", version: 4, epoch: L1, dirty: false, conflicted: false, mtime_ns: null, cursors: [] } as SnapshotFrame;
    for (const f of [old, snap("b", 4, L1, "gap", 0)]) {
      const res = ok(applyReset(r, f));
      expect(res.outcome).toBe("ignored");
      expect(res.replica).toBe(r);
    }
  });

  it("malformed: resync, and a requested reset stays requested", () => {
    let r = edit(live("a"), { from: 1, insert: "X" });
    r = ok(beginAttach(ok(noteError(r, "bad-seq")).replica)).replica;
    const whole = snap("b", 4, L1, "gap", 0) as unknown as Record<string, unknown>;
    const broken: Record<string, unknown>[] = [
      ...["reset", "epoch", "version", "doc", "landed"].map((k) => {
        const f = { ...whole };
        delete f[k];
        return f;
      }),
      { ...whole, version: "4" },
      { ...whole, doc: 7 },
      { ...whole, landed: -1 },
      { ...whole, reset: "other" },
    ];
    for (const f of broken) {
      const res = ok(applyReset(r, f as unknown as SnapshotFrame));
      expect(res.outcome, JSON.stringify(f)).toBe("resync");
      expect(res.replica, JSON.stringify(f)).toBe(r);
    }
    expect([r.pendingReset, r.attachedClient]).toEqual([true, null]);
  });

  it("malformed: a snapshot without the rest of the server's envelope is not taken", () => {
    const r = ok(beginAttach(edit(live("a"), { from: 1, insert: "X" }))).replica;
    const whole = snap("b", 4, L1, "gap", 0) as unknown as Record<string, unknown>;
    const without = (o: Record<string, unknown>, ...keys: string[]) => {
      const f = { ...o };
      for (const k of keys) delete f[k];
      return f;
    };
    const cursor = { id: 7, w: "win-1", anchor: 0, head: 1, version: 4 };
    const side = { conflict_disk_mtime_ns: "1765800000000000001", conflict_disk_side: "d2" };
    const broken: Record<string, unknown>[] = [
      without(whole, "path", "dirty", "conflicted", "mtime_ns", "cursors"),
      ...["path", "dirty", "conflicted", "mtime_ns", "cursors"].map((k) => without(whole, k)),
      { ...whole, path: null }, { ...whole, dirty: "false" }, { ...whole, conflicted: 0 },
      { ...whole, mtime_ns: 100 }, { ...whole, size: -1 }, { ...whole, size: "1" },
      { ...whole, cursors: {} }, { ...whole, cursors: [{ ...cursor, w: 1 }] },
      { ...whole, cursors: [{ ...cursor, anchor: -1 }] }, { ...whole, cursors: [without(cursor, "version")] },
      // The disk side is there exactly while conflicted.
      { ...whole, conflicted: true }, { ...whole, conflicted: true, ...without(side, "conflict_disk_mtime_ns") },
      { ...whole, conflicted: true, ...without(side, "conflict_disk_side") },
      { ...whole, conflicted: true, ...side, conflict_disk_mtime_ns: 5 },
      { ...whole, conflicted: true, ...side, conflict_disk_side: null },
      { ...whole, ...side }, { ...whole, conflict_disk_mtime_ns: null },
    ];
    for (const f of broken) {
      const res = ok(applyReset(r, f as unknown as SnapshotFrame));
      expect(res.outcome, JSON.stringify(f)).toBe("resync");
      expect(res.replica, JSON.stringify(f)).toBe(r);
    }
    // Whole, it is taken, conflicted with its disk side and with a size and a cursor too.
    for (const f of [whole, { ...whole, conflicted: true, ...side, size: 1, cursors: [cursor] }, { ...whole, conflicted: true, ...side, conflict_disk_mtime_ns: null }]) {
      const res = ok(applyReset(r, f as unknown as SnapshotFrame));
      expect(res.outcome, JSON.stringify(f)).toBe("asked");
      expect(res.replica.question?.theirs.text.toString()).toBe("b");
    }
  });

  it("row 1: a carriage return in N stops with T kept", () => {
    let r = edit(live("a"), { from: 1, insert: "X" });
    r = ok(noteError(r, "bad-seq")).replica;
    const res = answer(r, "a\r\nb", 4, L1, "gap", 0);
    expect(res.outcome).toBe("stopped");
    expect(res.replica.stopped).toBe("crlf");
    expect(replicaText(res.replica)).toBe("aX");
    expect([res.replica.attachedClient, res.replica.pendingReset, res.replica.poisoned]).toEqual(["c1", false, false]);
    expect([res.replica.base, res.replica.synced]).toEqual([null, null]);
  });

  describe("row 2: a pending question takes N as theirs", () => {
    /// Asking on `lineage`: S `a`, T `aX`, theirs `b` at (L2, 4).
    function asking(): Replica {
      const res = answer(edit(live("a"), { from: 1, insert: "X" }), "b", 4, L2, "lineage", 0);
      expect(res.replica.question?.why).toBe("lineage");
      return res.replica;
    }

    it("refreshes theirs and keeps the base and a known outcome", () => {
      const res = answer(asking(), "bc", 6, L2, "gap", 0);
      expect(res.outcome).toBe("refreshed");
      expect(res.viewChange).toBeNull();
      expect(res.replica.question).toMatchObject({ why: "lineage", unknownOutcome: false });
      expect(res.replica.question?.base?.toString()).toBe("a");
      expect(res.replica.question?.theirs).toMatchObject({ epoch: L2, version: 6 });
      expect(res.replica.question?.theirs.text.toString()).toBe("bc");
      expect(res.replica.attachedClient).toBe("c1");
      expect(replicaText(res.replica)).toBe("aX");
    });

    it("clears the base and marks the outcome unknown on lost", () => {
      const res = answer(asking(), "B", 0, L3, "lost", "unknown");
      expect(res.replica.question).toMatchObject({ base: null, unknownOutcome: true });
      expect(res.replica.question?.theirs).toMatchObject({ epoch: L3, version: 0 });
    });

    it("marks the outcome unknown on an unknown or invalid receipt", () => {
      expect(answer(asking(), "b", 4, L2, "gap", "unknown").replica.question?.unknownOutcome).toBe(true);
      expect(answer(asking(), "b", 4, L2, "gap", 3).replica.question?.unknownOutcome).toBe(true);
    });

    it("marks the outcome unknown after a poisoning, clearing the flags", () => {
      const r = ok(noteError(asking(), "behind-receipt")).replica;
      const res = answer(r, "b", 4, L2, "gap", 0);
      expect(res.replica.question?.unknownOutcome).toBe(true);
      expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([false, false]);
    });

    it("marks the outcome unknown while any inherited id is held", () => {
      const restored = holds(restoreFromRecovery(serializeForRecovery(asking()), "c2"));
      expect(restored.question?.unknownOutcome).toBe(false);
      const res = answer(restored, "b", 4, L2, "gap", 0);
      expect(res.outcome).toBe("refreshed");
      expect(res.replica.question?.unknownOutcome).toBe(true);
    });

    it("withdraws when N equals T", () => {
      const res = answer(asking(), "aX", 5, L2, "gap", 0);
      expect(res.outcome).toBe("withdrawn");
      expect(res.replica.question).toBeNull();
      expect(res.replica.base).toEqual({ epoch: L2, version: 5 });
      expect(res.replica.synced?.toString()).toBe("aX");
      expect(res.viewChange).toBeNull();
    });
  });

  describe("row 3: a replica holding only its text", () => {
    function textOnly(text: string): Replica {
      return holds(restoreFromRecovery({
        format: 2, clientId: "old", nextSeq: 6,
        held: { old: { minted: 5, sentUpTo: 5, landedUpTo: 5, landedEpoch: L1 } },
        base: null, synced: null, token: "100", queue: [], text, pendingReset: false, poisoned: false, question: null,
      }, "c2"));
    }

    it("adopts N equal to T", () => {
      const res = answer(textOnly("abc"), "abc", 3, L1, "first", 5);
      expect(res.outcome).toBe("adopted");
      expect(res.replica.base).toEqual({ epoch: L1, version: 3 });
      expect(res.replica.synced?.toString()).toBe("abc");
    });

    it("asks with no base otherwise", () => {
      const res = answer(textOnly("abc"), "abd", 3, L1, "first", 0);
      expect(res.outcome).toBe("asked");
      expect(res.replica.question).toMatchObject({ why: "no-base", base: null, unknownOutcome: true });
      expect(replicaText(res.replica)).toBe("abc");
    });
  });

  describe("row 4: lost", () => {
    it("adopts N equal to T", () => {
      const r = edit(live("a"), { from: 1, insert: "X" });
      const res = answer(r, "aX", 0, L3, "lost", "unknown");
      expect(res.outcome).toBe("adopted");
      expect(res.replica.base).toEqual({ epoch: L3, version: 0 });
      expect(queueOf(res.replica)).toEqual([]);
    });

    it("asks with no base otherwise, even with nothing queued", () => {
      for (const r of [edit(live("a"), { from: 1, insert: "X" }), live("aX")]) {
        const res = answer(r, "A", 0, L3, "lost", "unknown");
        expect(res.outcome).toBe("asked");
        expect(res.replica.question).toMatchObject({ why: "lost", base: null, unknownOutcome: true });
        expect(replicaText(res.replica)).toBe("aX");
      }
    });
  });

  describe("row 5: a gap receipt on the synced base", () => {
    /// S `a\nb\nc`, c1/1 sent (line a), c1/2 sent (line c), c1/3 unsent.
    function sentTwo(): Replica {
      let r = push(typeText(live("a\nb\nc"), "a1\nb\nc"));
      r = push(typeText(r, "a1\nb\nc2"));
      return typeText(r, "a1\nb3\nc2");
    }

    it("takes c's updates through the receipt into S and continues", () => {
      const res = answer(sentTwo(), "a1\nb\nc", 2, L1, "gap", 1);
      expect(res.outcome).toBe("push");
      expect(res.replica.synced?.toString()).toBe("a1\nb\nc");
      expect(res.replica.base).toEqual({ epoch: L1, version: 2 });
      expect(queueOf(res.replica).map((u) => u.seq)).toEqual([2, 3]);
      expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: 1, landedEpoch: L1 });
      expect(replicaText(res.replica)).toBe("a1\nb3\nc2");
      expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch?.updates.map((u) => u.seq)).toEqual([2, 3]);
    });

    it("asks instead when poisoned, from the untrimmed S", () => {
      const r = ok(noteError(sentTwo(), "bad-seq")).replica;
      const res = answer(r, "a1\nb\nc", 2, L1, "gap", 1);
      expect(res.outcome).toBe("asked");
      expect(res.replica.question).toMatchObject({ why: "unknown-outcome", unknownOutcome: true });
      expect(res.replica.question?.base?.toString()).toBe("a\nb\nc");
      expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([false, false]);
    });

    describe("an inherited id restored before its first attach, answered first", () => {
      function preAttach(): Replica {
        const lost = edit(loaded("a", null), { from: 1, insert: "X" });
        const r = holds(restoreFromRecovery(serializeForRecovery(lost), "c2"));
        expect(ok(beginAttach(r)).query).toEqual({ client: "c1", mtime_ns: "100" });
        return r;
      }

      it("asks on a positive receipt, which names no position to rebuild from", () => {
        const res = answer(preAttach(), "a", 3, L1, "first", 1);
        expect(res.outcome).toBe("asked");
        expect(res.replica.question).toMatchObject({ why: "unknown-outcome", unknownOutcome: true });
      });

      it("proceeds on landed: 0", () => {
        const res = answer(preAttach(), "a", 3, L1, "first", 0);
        expect(res.outcome).toBe("push");
        expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toEqual({
          type: "push", version: 3, epoch: L1, updates: [{ clientID: "c1", changes: [1, [0, "X"]], seq: 1 }],
        });
      });
    });
  });

  describe("row 6", () => {
    it("adopts N over an empty queue", () => {
      const res = answer(live("a\nb"), "a\nB", 5, L1, "gap", 0);
      expect(res.outcome).toBe("adopted");
      expect(res.viewChange?.apply(live("a\nb").state.doc).toString()).toBe("a\nB");
      expect(res.replica.base).toEqual({ epoch: L1, version: 5 });
    });

    it("adopts N equal to T and drops the queue, settling every id on N's epoch", () => {
      let r = confirm(edit(live("a"), { from: 1, insert: "X" }));
      r = push(edit(r, { from: 2, insert: "Y" }));
      expect(r.held.get("c1")).toMatchObject({ landedUpTo: 1, landedEpoch: L1 });
      const other = answer(r, "aXY", 9, L2, "lineage", "unknown");
      expect(other.outcome).toBe("adopted");
      expect(queueOf(other.replica)).toEqual([]);
      expect(other.replica.held.get("c1")).toMatchObject({ landedUpTo: 0, landedEpoch: L2 });
      const same = answer(r, "aXY", 3, L1, "gap", 2);
      expect(same.replica.held.get("c1")).toMatchObject({ landedUpTo: 2, landedEpoch: L1 });
    });
  });

  describe("row 7: an unknown outcome asks", () => {
    it("asks when a sent update meets an unknown receipt", () => {
      const r = push(edit(live("a\nb"), { from: 1, insert: "X" }));
      const res = answer(r, "a\nB", 3, L1, "gap", "unknown");
      expect(res.outcome).toBe("asked");
      expect(res.replica.question).toMatchObject({ why: "unknown-outcome", unknownOutcome: true });
      expect(res.replica.question?.base?.toString()).toBe("a\nb");
    });

    it("knows an update never sent, whatever the receipt", () => {
      const res = answer(edit(live("a"), { from: 1, insert: "X" }), "a", 3, L1, "gap", "unknown");
      expect(res.outcome).toBe("push");
    });
  });

  it("row 8: rebuilds at N equal to S with the queue, sent updates included under lineage and landed: 0", () => {
    const r = push(edit(live("a"), { from: 1, insert: "X" }));
    const res = answer(r, "a", 5, L2, "lineage", 0);
    expect(res.outcome).toBe("push");
    expect(res.viewChange).toBeNull();
    expect(res.replica.base).toEqual({ epoch: L2, version: 5 });
    expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toEqual({
      type: "push", version: 5, epoch: L2, updates: [{ clientID: "c1", changes: [1, [0, "X"]], seq: 1 }],
    });
  });

  it("row 9: lineage asks with base S", () => {
    const res = answer(edit(live("a\nb"), { from: 1, insert: "X" }), "a\nB", 2, L2, "lineage", 0);
    expect(res.outcome).toBe("asked");
    expect(res.replica.question).toMatchObject({ why: "lineage", unknownOutcome: false });
    expect(res.replica.question?.base?.toString()).toBe("a\nb");
  });

  describe("row 10: a reset that keeps fewer than half of S's lines asks", () => {
    it("counts lines without the final newline on either side", () => {
      const res = answer(typeText(live("a\nb\n\nc\nd"), "A\nb\n\nc\nd"), "a\nb\n", 3, L1, "gap", 0);
      expect(res.replica.question?.why).toBe("mostly-replaced");
      const blank = answer(typeText(live("\n"), "x\n"), "", 3, L1, "gap", 0);
      expect(blank.replica.question?.why).toBe("mostly-replaced");
    });

    it("merges at exactly half and asks at one line fewer", () => {
      const r = typeText(live("a\nb\nc\nd"), "a1\nb\nc\nd");
      const half = answer(r, "a\nb\nX\nY", 3, L1, "gap", 0);
      expect(half.outcome).toBe("merged");
      expect(replicaText(half.replica)).toBe("a1\nb\nX\nY");
      const fewer = answer(r, "a\nZ\nX\nY", 3, L1, "gap", 0);
      expect(fewer.outcome).toBe("asked");
      expect(fewer.replica.question?.why).toBe("mostly-replaced");
    });

    it("lets an empty S fall through to the merge", () => {
      const res = answer(typeText(live(""), "x"), "y", 3, L1, "gap", 0);
      expect(res.replica.question?.why).toBe("conflict");
    });
  });

  it("row 11: a conflicting merge asks with base S", () => {
    const res = answer(typeText(live("a\nb"), "A\nb"), "a2\nb", 3, L1, "gap", 0);
    expect(res.outcome).toBe("asked");
    expect(res.replica.question).toMatchObject({ why: "conflict", unknownOutcome: false });
    expect(res.replica.question?.base?.toString()).toBe("a\nb");
    expect(replicaText(res.replica)).toBe("A\nb");
  });

  describe("row 12: a clean merge", () => {
    it("adopts N when the merge is N", () => {
      const r = typeText(live("a\nb\nc\nd"), "A\nb\nc\nd");
      const res = answer(r, "A\nb\nc\nD", 3, L1, "gap", 0);
      expect(res.outcome).toBe("adopted");
      expect(queueOf(res.replica)).toEqual([]);
      expect(res.replica.nextSeq).toBe(r.nextSeq);
    });

    it("rebuilds at N with one fresh update to the merge, retiring the queued numbers", () => {
      let r = typeText(live("a\nb\nc\nd"), "A\nb\nc\nd");
      r = typeText(r, "A\nb\nc\nd\ne");
      const res = answer(r, "a\nb\nC\nd", 3, L1, "gap", 0);
      expect(res.outcome).toBe("merged");
      expect(replicaText(res.replica)).toBe("A\nb\nC\nd\ne");
      expect(res.viewChange?.apply(r.state.doc).toString()).toBe("A\nb\nC\nd\ne");
      expect(queueOf(res.replica).map((u) => [u.client, u.seq])).toEqual([["c1", 3]]);
      expect(res.replica.synced?.toString()).toBe("a\nb\nC\nd");
      expect(res.replica.nextSeq).toBe(4);
    });

    it("merges the same move on both sides beside edits apart from it", () => {
      const r = typeText(live("a\nb\nc\nd\ne\nf\ng\nh"), "b\nc\na\nd\ne\nf\ng\nH");
      const res = answer(r, "b\nc\na\nd\nE\nf\ng\nh", 3, L1, "gap", 0);
      expect(res.outcome).toBe("merged");
      expect(replicaText(res.replica)).toBe("b\nc\na\nd\nE\nf\ng\nH");
      expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch?.updates.map((u) => [u.clientID, u.seq])).toEqual([["c1", 2]]);
    });

    // A clean merge here would hold the moved `a` twice, or once where all
    // three texts hold it twice.
    const moves: [string, { s: string; t: string; n: string }][] = [
      ["double a moved line", { s: "a\nb\nc\nd\ne", t: "b\nc\na\nd\ne", n: "b\nc\nd\ne\na" }],
      ["double a moved line, T and N swapped", { s: "a\nb\nc\nd\ne", t: "b\nc\nd\ne\na", n: "b\nc\na\nd\ne" }],
      ["drop a moved line", { s: "a\nb\nc\nd\ne\na", t: "b\nc\na\nd\ne\na", n: "a\nb\nc\na\nd\ne" }],
      ["drop a moved line, T and N swapped", { s: "a\nb\nc\nd\ne\na", t: "a\nb\nc\na\nd\ne", n: "b\nc\na\nd\ne\na" }],
    ];

    it.each(moves)("asks where a clean merge would %s", (_name, { s, t, n }) => {
      const res = answer(typeText(live(s), t), n, 3, L1, "gap", 0);
      expect(res.outcome).toBe("asked");
      expect(res.viewChange).toBeNull();
      expect(res.replica.question).toMatchObject({ why: "conflict", unknownOutcome: false, theirs: { epoch: L1, version: 3 } });
      expect(res.replica.question?.base?.toString()).toBe(s);
      expect(res.replica.question?.theirs.text.toString()).toBe(n);
      expect(replicaText(res.replica)).toBe(t);
      expect(queueOf(res.replica)).toEqual([]);
      expect(ok(buildPushBatch(res.replica, OPEN_BOUNDS)).batch).toBeNull();
    });
  });
});

describe("receipts in the snapshot's epoch", () => {
  /// c1 has 1 landed in L1 and asks on a conflict in L1.
  function askingInL1(): Replica {
    let r = confirm(typeText(live("a\nb"), "a\nb1"));
    r = typeText(r, "A\nb1");
    const res = answer(r, "a2\nb1", 4, L1, "gap", 1);
    expect(res.replica.question).toMatchObject({ why: "conflict", unknownOutcome: false });
    expect(res.replica.held.get("c1")).toMatchObject({ landedUpTo: 1, landedEpoch: L1 });
    return res.replica;
  }

  it("reads landed: 0 in a new epoch against that epoch's watermark", () => {
    const res = answer(askingInL1(), "a2\nb1", 2, L2, "lineage", 0);
    expect(res.outcome).toBe("refreshed");
    expect(res.replica.question?.unknownOutcome).toBe(false);
  });

  it("restarts an id the answer does not confirm at 0 in a new epoch", () => {
    // A lands A/1 in L1; its copy restores as B, which attaches as B and
    // meets L2, so nothing in the answer speaks for A.
    const a = confirm(edit(live("a", 1, "A"), { from: 1, insert: "X" }));
    expect(a.held.get("A")).toMatchObject({ landedUpTo: 1, landedEpoch: L1 });
    const res = answer(holds(restoreFromRecovery(serializeForRecovery(a), "B")), "aX", 5, L2, "lineage", 0);
    expect(res.outcome).toBe("adopted");
    expect(res.replica.held.get("A")).toMatchObject({ landedUpTo: 0, landedEpoch: L2, inherited: true });
  });

  it("keeps the watermark through a withdrawal back onto the same epoch", () => {
    let r = typeText(askingInL1(), "a2\nb1");
    expect(r.question).toBeNull();
    expect(r.held.get("c1")).toMatchObject({ landedUpTo: 1, landedEpoch: L1 });
    r = push(typeText(r, "a2\nb1\nc"));
    const res = answer(r, "a2\nb1", 4, L1, "gap", 1);
    expect(res.outcome).toBe("push");
  });
});

describe("inherited ids fence a lost page's late request", () => {
  it("a delayed request of the lost page lands once, as an own entry that forces a reset", () => {
    const a = edit(live("a", 1, "A"), { from: 1, insert: "X" });
    const copy = serializeForRecovery(a);
    // A meets L2, keeps mine and sends A/2, which is delayed.
    let lostPage = answer(a, "b", 3, L2, "lineage", 0).replica;
    lostPage = ok(resolveQuestion(lostPage, "mine")).replica;
    const delayed = ok(buildPushBatch(lostPage, OPEN_BOUNDS)).batch!.updates[0];
    expect(delayed.seq).toBe(2);

    let b = holds(restoreFromRecovery(copy, "B"));
    b = answer(b, "b", 3, L2, "lineage", 0).replica;
    expect(b.question?.why).toBe("lineage");
    b = ok(resolveQuestion(b, "mine")).replica;
    expect(b.held.has("A")).toBe(true);
    b = attaching(b);
    const met = ok(applyResume(b, frame(3, L2, [delayed])));
    expect(met.outcome).toBe("mismatch");
    expect(replicaText(met.replica)).toBe("aX");
    const reset = answer(met.replica, "aX", 4, L2, "gap", 0);
    expect(reset.outcome).toBe("adopted");
    expect(replicaText(reset.replica)).toBe("aX");
    expect(queueOf(reset.replica)).toEqual([]);
  });

  it("an equal-text fork inside the tail fails the own comparison and asks with T kept", () => {
    // p1 at (L1, 7) over `aa` queues X at 1 and saves its copy.
    const p1 = edit(live("aa", 7), { from: 1, insert: "X" });
    const copy = serializeForRecovery(p1);
    // A peer inserts `a` at 0; stepped, p1's form puts X after two `a`s.
    const stepped = ok(receiveUpdates(p1, frame(7, L1, [{ clientID: "p", changes: [[0, "a"], 2] }]))).replica;
    expect(queueOf(stepped)[0].changes.toJSON()).toEqual([2, [0, "X"], 1]);

    // After a rewind another peer reached `aaa` by inserting at 2, and p1's
    // form landed at 9. The restored copy steps the second history.
    const r = attaching(holds(restoreFromRecovery(copy, "c2")));
    const res = ok(applyResume(r, frame(7, L1, [
      { clientID: "q", changes: [2, [0, "a"]] },
      { clientID: "c1", changes: [2, [0, "X"], 1], seq: 1 },
    ])));
    expect(res.outcome).toBe("mismatch");
    expect([res.replica.pendingReset, res.replica.poisoned]).toEqual([true, true]);
    expect(ok(beginAttach(res.replica)).query.snapshot).toBe(1);
    const reset = answer(res.replica, "aaXa", 9, L1, "gap", 1);
    expect(reset.outcome).toBe("asked");
    expect(reset.replica.question).toMatchObject({ why: "unknown-outcome", unknownOutcome: true });
    expect(replicaText(reset.replica)).toBe("aXa");
  });
});
