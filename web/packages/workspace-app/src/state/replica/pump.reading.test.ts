import { describe, expect, it } from "vitest";
import {
  answer,
  diskState,
  echo,
  errorFrame,
  flushFrame,
  hello,
  L1,
  L2,
  land,
  live,
  load,
  peer,
  pushFailed,
  pushOk,
  reply,
  resume,
  rig,
  seqs,
  settle,
  snapshot,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import { MAX_SEQ, type Replica } from "./replica";

function status(t: Rig): string {
  return t.pump.reading().status;
}

describe("status", () => {
  it("is saved with nothing outstanding, offline with work and no transport, unsaved with work over a live socket", () => {
    const t = rig();
    expect(status(t)).toBe("saved");
    type(t, "b");
    expect(status(t)).toBe("offline");
    t.pump.start();
    expect(status(t)).toBe("offline");
    const s = answer(t);
    expect(status(t)).toBe("unsaved");
    land(s);
    expect(status(t)).toBe("saved");
  });

  it("stays saved when the transport alone goes", () => {
    const t = rig();
    const s = live(t);
    s.drop();
    expect(status(t)).toBe("saved");
  });

  it("counts the sync route as the transport while it is the one that last answered, however long ago", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.drop();
    expect(status(t)).toBe("offline");
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(status(t)).toBe("unsaved");
    t.clock.advance(4000);
    expect(status(t)).toBe("unsaved");
    // The exchange carrying the edit is lost: the route no longer counts.
    const changes = t.host.changes;
    t.net.sync.resolve({ status: 503, body: null });
    await settle();
    expect(status(t)).toBe("offline");
    expect(t.host.changes).toBe(changes + 1);
  });

  it("counts a socket that answered after the sync route as the transport, and nothing once it closes", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    const carried = t.net.sync;
    t.clock.advance(1000);
    reply(carried, [hello(), resume(1), ...diskState()]);
    await settle();
    // The socket's retry came due during the exchange: it dials as the exchange ends.
    const s = t.net.socket;
    answer(t, s);
    expect(status(t)).toBe("unsaved");
    s.drop();
    expect(status(t)).toBe("offline");
  });

  it("is not saved while a question, a pending reset or a Save is open, even with nothing queued", async () => {
    const asking = rig();
    asking.pump.start();
    type(asking, "b");
    answer(asking, asking.net.socket);
    const s = asking.net.socket;
    s.drop();
    asking.clock.advance(1000);
    asking.net.socket.deliver(hello(), snapshot("z", 4, "lineage", 0, {}, L2));
    expect(asking.host.r.question).not.toBeNull();
    expect([status(asking), asking.pump.settledNow()]).toEqual(["unsaved", false]);

    const saving = rig();
    live(saving);
    const saved = saving.pump.save();
    expect([status(saving), saving.pump.settledNow()]).toEqual(["unsaved", false]);
    saving.clock.advance(3000);
    expect(status(saving)).toBe("unsaved");
    reply(saving.net.sync, [hello(), resume(1), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)]);
    await settle();
    expect(await saved).toBe("saved");
    expect(status(saving)).toBe("saved");

    // A malformed frame of its own the server names asks for a snapshot, with nothing queued.
    const resetting = rig();
    const r = live(resetting);
    r.deliver(errorFrame("malformed-frame"));
    expect(resetting.host.r.pendingReset).toBe(true);
    expect([status(resetting), resetting.pump.settledNow()]).toEqual(["offline", false]);
    resetting.clock.advance(1000);
    resetting.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0));
    expect([status(resetting), resetting.pump.settledNow()]).toEqual(["saved", true]);
  });

  it("is not saved while the history is poisoned or an id distrusted, with nothing queued", async () => {
    const patches: [string, Partial<Replica>][] = [
      ["a pending reset", { pendingReset: true }],
      ["a poisoned history", { poisoned: true }],
      ["a distrusted id", { distrusted: new Set(["c1"]) }],
    ];
    for (const [name, patch] of patches) {
      const t = rig();
      live(t);
      t.host.r = { ...t.host.r, ...patch };
      expect([name, status(t), t.pump.settledNow()]).toEqual([name, "unsaved", false]);
      let settled: string | null = null;
      void t.pump.whenSettled(1000, new AbortController().signal).then((result) => {
        settled = result;
      });
      t.pump.kick();
      await settle();
      expect([name, settled === "settled"]).toEqual([name, false]);
    }
  });

  it("says while input is held unnumbered at the last number, until a fresh allocator numbers it", () => {
    const base = load("a");
    const r: Replica = {
      ...base,
      nextSeq: MAX_SEQ - 1,
      held: new Map([["c1", { minted: MAX_SEQ - 2, sentUpTo: MAX_SEQ - 2, landedUpTo: MAX_SEQ - 2, landedEpoch: L1, inherited: false }]]),
    };
    const t = rig(r);
    const s = live(t);
    expect(t.pump.reading().numberingHeld).toBe(false);
    type(t, "b");
    expect(t.pump.reading().numberingHeld).toBe(false);
    type(t, "c");
    expect(t.pump.reading()).toMatchObject({ numberingHeld: true, status: "unsaved" });
    const changes = t.host.changes;
    s.deliver(echo(s.lastPush()));
    expect(t.pump.reading().numberingHeld).toBe(false);
    expect(t.host.changes).toBeGreaterThan(changes);
    expect(t.host.r.clientId).toBe("f1");
    s.deliver(pushOk(2));
    expect(t.net.socket.query.client).toBe("f1");
  });
});

describe("latches", () => {
  it("holds a record failure until its work is confirmed, through peers, clean flushes, disconnects and a reset that asks", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushFailed(1, "quota"));
    s.deliver(peer(1, { from: 0, insert: "P" }, 1), flushFrame(false));
    expect(t.pump.reading().recordFailure).toBe("quota");
    s.drop();
    expect(t.pump.reading().recordFailure).toBe("quota");
    t.clock.advance(1000);
    answer(t);
    expect(t.pump.reading().recordFailure).toBe("quota");
    // The next attach is answered by a reset that asks: the question holds the work, and nothing is queued.
    t.net.socket.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), snapshot("z", 4, "lineage", 0, {}, L2));
    expect([t.host.r.question?.why, seqs(t)]).toEqual(["lineage", []]);
    expect(t.pump.reading()).toMatchObject({ recordFailure: "quota", status: "unsaved" });
    // A peer brings theirs to T: the server's text holds the work, and the question is withdrawn.
    t.net.socket.deliver(peer(1, { from: 0, to: 1, insert: "Pab" }, 4, L2));
    expect(t.host.r.question).toBeNull();
    expect(t.pump.reading()).toMatchObject({ recordFailure: null, status: "saved" });
  });

  it("clears a record failure when an answer leaves nothing queued", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    const pushed = s.lastPush();
    s.deliver(pushFailed(1, "quota"));
    s.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), resume(1, undefined, pushed.updates));
    expect(t.pump.reading()).toMatchObject({ recordFailure: null, status: "saved" });
  });

  it("holds a flush error on a settled replica until a clean flush, past dirty ones", () => {
    const t = rig();
    const s = live(t);
    s.deliver(flushFrame(true, "EIO"));
    expect(t.pump.reading()).toMatchObject({ flushError: "EIO", status: "unsaved", recordFailure: null });
    s.deliver(flushFrame(true));
    expect(t.pump.reading().flushError).toBe("EIO");
    s.deliver(flushFrame(false));
    expect(t.pump.reading()).toMatchObject({ flushError: null, status: "saved" });
  });

  it("sets no failure on a dirty flush without an error", () => {
    const t = rig();
    const s = live(t);
    s.deliver(flushFrame(true));
    expect(t.pump.reading()).toMatchObject({ flushError: null, status: "saved" });
  });

  it("holds a disk conflict from a live frame or a snapshot until an inactive one", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "conflict", active: true, disk_side: "d1" });
    expect(t.pump.reading()).toMatchObject({ conflict: true, status: "unsaved" });
    s.deliver({ type: "conflict", active: false });
    expect(t.pump.reading()).toMatchObject({ conflict: false, status: "saved" });

    s.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0, { conflicted: true, conflict_disk_mtime_ns: null, conflict_disk_side: "d2" }));
    expect(t.pump.reading().conflict).toBe(true);
    t.net.socket.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0, { conflicted: false }));
    expect(t.pump.reading()).toMatchObject({ conflict: false, status: "saved" });
  });

  it("names a size block and holds it as a failure", () => {
    const t = rig();
    t.host.maxEditableBytes = 4;
    live(t);
    type(t, "xxxxxx");
    expect(t.pump.reading()).toMatchObject({ sizeBlocked: "over-budget", status: "unsaved" });
  });

  it("calls changed once per change of the reading, and only then", () => {
    const t = rig();
    const seen: string[] = [];
    t.host.changed = () => seen.push(t.pump.reading().status);
    type(t, "b");
    t.pump.start();
    const s = answer(t);
    s.deliver({ type: "cursor", id: 2, w: "w2", anchor: 0, head: 0, version: 1 });
    s.deliver(echo(s.lastPush()));
    expect(seen).toEqual(["offline", "unsaved", "saved"]);
  });
});

describe("close support", () => {
  it("settles on the echo, before push-ok", async () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    expect(t.pump.settledNow()).toBe(false);
    const settled = t.pump.whenSettled(2000, new AbortController().signal);
    s.deliver(echo(s.lastPush()));
    expect(await settled).toBe("settled");
    expect(t.pump.settledNow()).toBe(true);
  });

  it("ends as down when the transport goes with work outstanding, or at once without one", async () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    const down = t.pump.whenSettled(2000, new AbortController().signal);
    s.drop();
    expect(await down).toBe("down");
    expect(await t.pump.whenSettled(2000, new AbortController().signal)).toBe("down");
  });

  it("ends on abort or at the absolute deadline, and leaves no timer or listener behind", async () => {
    const t = rig();
    live(t);
    type(t, "b");
    const pending = t.clock.pending();
    const controller = new AbortController();
    const aborted = t.pump.whenSettled(2000, controller.signal);
    expect(t.clock.pending()).toBe(pending + 1);
    controller.abort();
    expect(await aborted).toBe("abort");
    expect(t.clock.pending()).toBe(pending);
    expect(await t.pump.whenSettled(2000, controller.signal)).toBe("abort");

    const deadline = t.pump.whenSettled(1500, new AbortController().signal);
    t.clock.advance(1499);
    t.clock.advance(1);
    expect(await deadline).toBe("deadline");
    expect(await t.pump.whenSettled(1500, new AbortController().signal)).toBe("deadline");
  });

  it("sends nothing while frozen, fencing what was in flight, and reattaches on thaw", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    t.pump.freeze();
    expect(s.closed).toBe(true);
    type(t, "c");
    t.clock.advance(60_000);
    expect(t.net.sockets).toHaveLength(1);
    expect(t.net.syncs).toHaveLength(0);
    t.pump.thaw();
    expect(t.net.sockets).toHaveLength(2);
    answer(t);
    expect(t.net.socket.lastPush().updates.map((u) => u.seq)).toEqual([1, 2]);
  });

  it("pushes nothing behind the host's barrier, and fences a socket that speaks behind it", () => {
    const t = rig();
    const s = live(t);
    t.host.barrier = true;
    type(t, "b");
    expect(s.pushes()).toHaveLength(0);
    s.deliver({ type: "cursor-gone", id: 2 });
    expect(s.closed).toBe(true);
    t.clock.advance(60_000);
    expect(t.net.sockets).toHaveLength(1);
    t.host.barrier = false;
    t.pump.kick();
    answer(t);
    expect(t.net.socket.pushes()).toHaveLength(1);
  });

  it("retires for good: transports shut, later calls do nothing", async () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    const reading = t.pump.reading();
    t.pump.retire();
    expect(s.closed).toBe(true);
    type(t, "c");
    t.pump.wake({ gapMs: 60_000, suspended: true });
    t.pump.thaw();
    t.pump.start();
    t.clock.advance(60_000);
    expect(t.net.sockets).toHaveLength(1);
    expect(await t.pump.save()).toBe("unavailable");
    expect(await t.pump.whenSettled(1000, new AbortController().signal)).toBe("down");
    expect(t.pump.reading()).toEqual(reading);
    expect(t.pump.settledNow()).toBe(false);
  });

  it("retires itself when the host's binding is gone, installing nothing", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    const before = t.host.r;
    t.host.bound = false;
    s.deliver(echo(s.lastPush()));
    expect(s.closed).toBe(true);
    expect(t.host.r).toBe(before);
  });
});
