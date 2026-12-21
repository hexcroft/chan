import { describe, expect, it } from "vitest";
import {
  answer,
  echo,
  flushFrame,
  hello,
  L2,
  land,
  live,
  peer,
  pushFailed,
  reply,
  resume,
  rig,
  settle,
  snapshot,
  type,
  type Rig,
} from "../../__tests__/replicaPump";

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

  it("counts an exchange answered within 4,000 ms as a transport", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1)]);
    await settle();
    expect(status(t)).toBe("unsaved");
    const changes = t.host.changes;
    t.clock.advance(3999);
    expect(status(t)).toBe("unsaved");
    t.clock.advance(1);
    expect(status(t)).toBe("offline");
    expect(t.host.changes).toBe(changes + 1);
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
    expect([status(saving), saving.pump.settledNow()]).toEqual(["offline", false]);
    reply(saving.net.sync, [hello(), resume(1), flushFrame(false)]);
    await settle();
    expect(await saved).toBe("saved");
    expect(status(saving)).toBe("saved");
  });
});

describe("latches", () => {
  it("holds a record failure until push-ok, through peers, clean flushes and disconnects", () => {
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
    land(t.net.socket);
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
    t.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0, { conflicted: true, conflict_disk_side: "d2" }));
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
