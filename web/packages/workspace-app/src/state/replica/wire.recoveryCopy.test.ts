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
  receiveUpdates,
  replicaText,
  restoreFromRecovery,
  serializeForRecovery,
  type Replica,
} from "./replica";
import { OPEN_BOUNDS } from "../../__tests__/replicaBounds";
import { readReplicaCopy, type ReplicaCopy, type UpdateJson, type UpdatesFrame } from "./wire";

const L1 = "1".repeat(32);
const L2 = "2".repeat(32);

function loaded(content: string, base: { epoch: string; version: number } | null, clientId = "c1", mtimeNs = "100"): Replica {
  return loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: base?.epoch ?? null, authorityVersion: base?.version ?? null, mtimeNs, maxEditableBytes: 2097152,
  }, clientId);
}

function frame(version: number, epoch: string, updates: UpdateJson[]): UpdatesFrame {
  return { type: "updates", version, epoch, updates };
}

function attaching(r: Replica): Replica {
  return noteHello(beginAttach(r).replica, ["lineage"]).replica;
}

function attached(r: Replica): Replica {
  const s = attaching(r);
  return applyResume(s, frame(s.base!.version, s.base!.epoch, [])).replica;
}

function edit(r: Replica, spec: ChangeSpec): Replica {
  return applyLocalTransaction(r, ChangeSet.of(spec, r.state.doc.length)).replica;
}

/// The copy as storage gives it back.
function stored(r: Replica): ReplicaCopy {
  return JSON.parse(JSON.stringify(serializeForRecovery(r)));
}

/// A stored copy with one relation broken.
function broken(copy: ReplicaCopy, mutate: (c: any) => void): unknown {
  const c = JSON.parse(JSON.stringify(copy));
  mutate(c);
  return c;
}

/// Two typed inserts queued under c1 over "ab": T is "QabR".
function live(): ReplicaCopy {
  return stored(edit(edit(attached(loaded("ab", { epoch: L1, version: 1 })), { from: 0, insert: "Q" }), { from: 3, insert: "R" }));
}

/// c1/1 and c1/2 from a lost page, then c2/1 under the restoring page's
/// allocator. Every change replaces one character, so any order applies.
function twoRuns(): ReplicaCopy {
  let r = attached(loaded("abc", { epoch: L1, version: 1 }));
  r = edit(r, { from: 0, to: 1, insert: "X" });
  r = edit(r, { from: 1, to: 2, insert: "Y" });
  const back = restoreFromRecovery(stored(r), "c2");
  return stored(edit(back, { from: 2, to: 3, insert: "Z" }));
}

/// c1/1 landed by its echo, c1/2 queued.
function landed(): ReplicaCopy {
  let r = attached(loaded("abc", { epoch: L1, version: 1 }));
  r = edit(r, { from: 3, insert: "d" });
  r = buildPushBatch(r, OPEN_BOUNDS).replica;
  r = receiveUpdates(r, frame(1, L1, [{ clientID: "c1", changes: [3, [0, "d"]], seq: 1 }])).replica;
  return stored(edit(r, { from: 4, insert: "e" }));
}

/// Asking after a lineage reset: T "aX", theirs "b".
function asking(): ReplicaCopy {
  const r = attaching(edit(attached(loaded("a", { epoch: L1, version: 1 })), { from: 1, insert: "X" }));
  return stored(applyReset(r, { type: "snapshot", path: "n.md", doc: "b", version: 4, epoch: L2, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset: "lineage", landed: 0 }).replica);
}

/// Stopped by an older server: T "Xabc" as text only.
function stopped(): ReplicaCopy {
  return stored(noteHello(edit(loaded("abc", { epoch: L1, version: 1 }), { from: 0, insert: "X" }), undefined).replica);
}

/// A copy with no queue at all.
function idle(): ReplicaCopy {
  return stored(attached(loaded("ab", { epoch: L1, version: 1 })));
}

/// What a page restoring `copy` would show.
function restoredText(copy: ReplicaCopy): string {
  return replicaText(restoreFromRecovery(copy, "fresh"));
}

describe("readReplicaCopy accepts", () => {
  it("a live copy with its queue, unchanged through JSON", () => {
    const copy = live();
    expect(copy.queue.map((u) => [u.client, u.seq])).toEqual([["c1", 1], ["c1", 2]]);
    const read = readReplicaCopy(copy);
    expect(read).toEqual(copy);
    expect(restoredText(read!)).toBe("QabR");
  });

  it("two runs from a restored copy, each contiguous", () => {
    const copy = twoRuns();
    expect(copy.queue.map((u) => [u.client, u.seq])).toEqual([["c1", 1], ["c1", 2], ["c2", 1]]);
    expect(readReplicaCopy(copy)).toEqual(copy);
  });

  it("a mapped-empty update, which keeps its number", () => {
    let r = attached(loaded("abcde", { epoch: L1, version: 1 }));
    r = edit(r, { from: 2, to: 3 });
    r = edit(r, { from: 0, insert: "Q" });
    r = receiveUpdates(r, frame(1, L1, [{ clientID: "p", changes: ChangeSet.of({ from: 1, to: 4 }, 5).toJSON() }])).replica;
    const copy = stored(r);
    expect(copy.queue[0]).toEqual({ client: "c1", seq: 1, changes: [2] });
    expect(readReplicaCopy(copy)).toEqual(copy);
    expect(restoredText(copy)).toBe("Qae");
  });

  it("a pre-attach live copy: synced text with no base", () => {
    const copy = stored(edit(loaded("a", null, "c1", "77"), { from: 1, insert: "X" }));
    expect(copy).toMatchObject({ base: null, synced: "a", text: null });
    expect(readReplicaCopy(copy)).toEqual(copy);
  });

  it("a held id spelled __proto__, as an own entry", () => {
    const copy = stored(edit(attached(loaded("a", { epoch: L1, version: 1 }, "__proto__")), { from: 1, insert: "X" }));
    const read = readReplicaCopy(copy);
    expect(read).not.toBeNull();
    expect(Object.keys(read!.held)).toEqual(["__proto__"]);
    expect(Object.hasOwn(read!.held, "__proto__")).toBe(true);
    expect(read!.held["__proto__"]).toEqual(copy.held["__proto__"]);
    expect(restoredText(read!)).toBe("aX");
  });

  it("a settled copy whose id carries the epoch at nothing landed", () => {
    const r = attaching(loaded("a", { epoch: L1, version: 1 }));
    const copy = stored(applyReset(r, { type: "snapshot", path: "n.md", doc: "a", version: 2, epoch: L1, dirty: false, conflicted: false, mtime_ns: null, cursors: [], reset: "first", landed: 0 }).replica);
    expect(copy.held.c1).toEqual({ minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: L1 });
    expect(readReplicaCopy(copy)).toEqual(copy);
  });

  it("a landed run with the rest queued", () => {
    const copy = landed();
    expect(copy.held.c1).toEqual({ minted: 2, sentUpTo: 1, landedUpTo: 1, landedEpoch: L1 });
    expect(copy.queue.map((u) => u.seq)).toEqual([2]);
    expect(readReplicaCopy(copy)).toEqual(copy);
  });

  it("an asking copy and a stopped copy, each as its text", () => {
    const ask = asking();
    expect(ask).toMatchObject({ synced: null, base: null, text: "aX", queue: [], question: { why: "lineage", base: "a" } });
    expect(readReplicaCopy(ask)).toEqual(ask);
    const stop = stopped();
    expect(stop).toMatchObject({ synced: null, base: null, text: "Xabc", queue: [], question: null });
    expect(readReplicaCopy(stop)).toEqual(stop);
  });

  it("a built update", () => {
    const copy = live();
    copy.queue[0].built = true;
    expect(readReplicaCopy(copy)?.queue[0]).toEqual({ ...copy.queue[0], built: true });
  });
});

describe("readReplicaCopy refuses", () => {
  // Each fixture reads as valid before one relation is broken.
  it.each([live(), twoRuns(), landed(), asking(), stopped(), idle()])("nothing in its fixtures (%#)", (copy) => {
    expect(readReplicaCopy(copy)).toEqual(copy);
  });

  it.each<[string, () => ReplicaCopy, (c: any) => void]>([
    // Rule 1: types and the wire alphabet.
    ["a missing field", live, (c) => delete c.poisoned],
    ["another format", live, (c) => (c.format = 1)],
    ["a held id outside the alphabet", live, (c) => {
      c.clientId = "c 1";
      c.held = { "c 1": c.held.c1 };
      for (const u of c.queue) u.client = "c 1";
    }],
    ["a held id longer than 64", live, (c) => {
      const id = "a".repeat(65);
      c.clientId = id;
      c.held = { [id]: c.held.c1 };
      for (const u of c.queue) u.client = id;
    }],
    ["an idle held id outside the alphabet", live, (c) => (c.held["c 2"] = { minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: null })],
    ["a built flag that is not true", live, (c) => (c.queue[0].built = false)],
    ["a negative watermark", landed, (c) => (c.held.c1.landedUpTo = -1)],
    ["an unknown ask reason", asking, (c) => (c.question.why = "later")],
    ["theirs with no version", asking, (c) => delete c.question.theirs.version],
    // Rule 2: ownership.
    ["the allocator not held", live, (c) => (c.clientId = "zz")],
    ["a queued client not held", twoRuns, (c) => delete c.held.c1],
    // Rule 3: counters.
    ["nextSeq other than minted + 1", live, (c) => (c.nextSeq += 1)],
    ["sentUpTo above minted", live, (c) => (c.held.c1.sentUpTo = 3)],
    ["landedUpTo above sentUpTo", landed, (c) => (c.held.c1.sentUpTo = 0)],
    ["landedUpTo above 0 with no epoch", landed, (c) => (c.held.c1.landedEpoch = null)],
    // Rule 4: runs.
    ["a run split by another id", twoRuns, (c) => (c.queue = [c.queue[0], c.queue[2], c.queue[1]])],
    ["a gap in a run", live, (c) => {
      c.queue[1].seq = 3;
      c.held.c1.minted = 3;
      c.nextSeq = 4;
    }],
    ["a run's first seq not above landedUpTo", landed, (c) => (c.queue[0].seq = 1)],
    ["a run's last seq above minted", live, (c) => {
      c.held.c1.minted = 1;
      c.nextSeq = 2;
    }],
    // Rule 5: live and plain.
    ["a live copy with text", live, (c) => (c.text = "QabR")],
    ["a plain copy with a queue", stopped, (c) => (c.queue = [{ client: "c1", seq: 1, changes: [4] }])],
    ["a plain copy with no text", stopped, (c) => (c.text = null)],
    ["an asking copy with synced text", asking, (c) => (c.synced = "a")],
    ["no synced text but a base", stopped, (c) => (c.base = { epoch: L1, version: 1 })],
    // Rule 6: changes and line breaks.
    ["a change of the wrong length", live, (c) => (c.queue[1].changes = [[0, "R"], 2])],
    ["a change that is not change JSON", live, (c) => (c.queue[0].changes = "nope")],
    ["a change with a bad section", live, (c) => (c.queue[0].changes = [["x"]])],
    ["a change with a negative length", live, (c) => (c.queue[0].changes = [[0, "Q"], -1, 3])],
    // One unit inserted, as "Q" was, so the next change still applies.
    ["an inserted line holding LF", live, (c) => (c.queue[0].changes = [[0, "\n"], 2])],
    ["an inserted line holding CR", live, (c) => (c.queue[0].changes = [[0, "\r"], 2])],
    ["a CR in synced", idle, (c) => (c.synced = "a\rb")],
    ["a CR in a plain copy's text", stopped, (c) => (c.text = "X\rabc")],
    ["a CR in the question's base", asking, (c) => (c.question.base = "a\r")],
    ["a CR in theirs", asking, (c) => (c.question.theirs.text = "b\r")],
  ])("%s", (_name, fixture, mutate) => {
    expect(readReplicaCopy(broken(fixture(), mutate))).toBeNull();
  });

  it("a value that is not a copy object", () => {
    for (const x of [null, undefined, [], "copy", 2, [live()]]) expect(readReplicaCopy(x)).toBeNull();
  });

  it("without throwing, a value whose field throws when read", () => {
    const copy: Record<string, unknown> = { ...live() };
    Object.defineProperty(copy, "held", { enumerable: true, get: () => { throw new Error("boom"); } });
    expect(readReplicaCopy(copy)).toBeNull();
  });
});
