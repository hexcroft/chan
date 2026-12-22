import { describe, expect, it } from "vitest";
import { ChangeSet } from "@codemirror/state";
import { answer, edit, L1, load, rig, seqs, settle, text, type, type Rig } from "../../__tests__/replicaPump";
import type { SaveResult } from "./pump";
import { applyLocalTransaction, MAX_SEQ, queueOf, restoreFromRecovery, serializeForRecovery, stopReplica, type Replica } from "./replica";

/// A restored load whose lost page left `b` queued under `x`, with `c1` the fresh allocator.
function restored(): Replica {
  const lost = load("a", "x");
  const len = lost.state.doc.length;
  const typed = applyLocalTransaction(lost, ChangeSet.of({ from: len, insert: "b" }, len)).replica;
  return restoreFromRecovery(serializeForRecovery(typed), "c1");
}

/// A Save's result as it stands once its continuations ran, beside the sync requests posted: a Save that posted one would wait for its reply.
async function saveNow(t: Rig): Promise<[SaveResult | null, number]> {
  let result: SaveResult | null = null;
  void t.pump.save().then((r) => {
    result = r;
  });
  await settle();
  return [result, t.net.syncs.length];
}

describe("the names the page holds", () => {
  it("reads saved on a clean tab that waits for its name, showing the wait, and answers a Save blocked", async () => {
    const t = rig();
    t.host.ownsIds = new Set();
    t.pump.start();
    t.clock.advance(60_000);
    expect([t.net.sockets.length, t.pump.reading().status, t.pump.reading().awaitingOwner]).toEqual([0, "saved", "c1"]);
    expect(await saveNow(t)).toEqual(["blocked", 0]);
    expect(t.pump.reading()).toMatchObject({ status: "saved", awaitingOwner: "c1" });
    expect(t.pump.settledNow()).toBe(true);
  });

  it("attaches on neither transport under a name the page does not hold, asks for it once, and attaches on the kick after the grant", async () => {
    const t = rig();
    t.host.ownsIds = new Set();
    t.pump.start();
    type(t, "b");
    t.pump.kick();
    t.clock.advance(60_000);
    t.pump.wake({ gapMs: 60_000, suspended: true });
    expect([t.net.sockets.length, t.net.syncs.length]).toEqual([0, 0]);
    expect(t.host.wanted).toEqual(["c1"]);
    expect(t.pump.reading()).toMatchObject({ awaitingOwner: "c1", status: "unsaved" });
    expect(await saveNow(t)).toEqual(["blocked", 0]);
    t.host.ownsIds = new Set(["c1"]);
    t.pump.kick();
    expect(t.net.socket.query.client).toBe("c1");
    answer(t);
    expect(t.net.socket.lastPush().updates.map((u) => [u.clientID, u.seq])).toEqual([["c1", 1]]);
    expect(t.pump.reading().awaitingOwner).toBeNull();
    expect(t.host.wanted).toEqual(["c1"]);
  });

  it("pushes an inherited run only while the page still holds its id, asking for it again when lost after the attach", async () => {
    const t = rig(restored());
    t.host.ownsIds = new Set(["x", "c1"]);
    t.pump.start();
    const s = t.net.socket;
    expect(s.query.client).toBe("x");
    t.host.ownsIds = new Set(["c1"]);
    answer(t);
    type(t, "c");
    expect(s.pushes()).toHaveLength(0);
    expect(t.host.wanted).toEqual(["x"]);
    expect(t.pump.reading()).toMatchObject({ awaitingOwner: "x", status: "unsaved" });
    expect(await saveNow(t)).toEqual(["blocked", 0]);
    t.host.ownsIds = new Set(["x", "c1"]);
    t.pump.kick();
    expect(s.lastPush().updates.map((u) => [u.clientID, u.seq])).toEqual([["x", 1]]);
    expect([t.pump.reading().awaitingOwner, t.host.wanted, seqs(t), text(t)]).toEqual([null, ["x"], [1, 1], "abc"]);
  });

  it("attaches a Save under the fresh id its build moved the allocator to only once the page holds that name, asking for it once", async () => {
    // The edit and its undo take the allocator's last two numbers, and their run is over the budget.
    const top = MAX_SEQ - 3;
    const t = rig({ ...load("a"), nextSeq: top + 1, held: new Map([["c1", { minted: top, sentUpTo: top, landedUpTo: top, landedEpoch: L1, inherited: false }]]) });
    t.host.maxEditableBytes = 4;
    t.host.ownsIds = new Set(["c1"]);
    t.pump.start();
    answer(t);
    // The Save's drain hands the edit over, so its own build replaces the run, under a fresh allocator at the last number.
    let drained = false;
    t.host.onDrain = () => {
      if (drained) return;
      drained = true;
      type(t, "xxxxxx");
      edit(t, { from: 1, to: 7, insert: "b" });
    };
    expect(await saveNow(t)).toEqual(["blocked", 0]);
    expect(queueOf(t.host.r).map((u) => [u.client, u.seq])).toEqual([["f1", 1]]);
    expect([t.host.wanted, t.pump.reading().awaitingOwner, t.host.r.held.get("f1")?.sentUpTo]).toEqual([["f1"], "f1", 0]);
    expect(t.net.sockets.every((s) => s.closed || s.query.client !== "f1")).toBe(true);
    t.host.ownsIds = new Set(["c1", "f1"]);
    t.pump.kick();
    expect(t.net.socket.query.client).toBe("f1");
    answer(t);
    expect(t.net.socket.lastPush().updates.map((u) => [u.clientID, u.seq])).toEqual([["f1", 1]]);
    expect([text(t), t.host.wanted]).toEqual(["ab", ["f1"]]);
  });

  it("waits for no name once the load stops", () => {
    const t = rig();
    t.host.ownsIds = new Set();
    t.pump.start();
    expect(t.pump.reading().awaitingOwner).toBe("c1");
    t.host.apply(stopReplica(t.host.r, "moved"));
    t.pump.kick();
    expect(t.pump.reading()).toMatchObject({ stop: "moved", awaitingOwner: null });
    expect([t.net.sockets.length, t.host.wanted]).toEqual([0, ["c1"]]);
  });
});
