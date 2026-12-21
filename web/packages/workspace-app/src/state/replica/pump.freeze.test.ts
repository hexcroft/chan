// A freeze ends everything the pump had issued at once: the socket, any exchange (a Save that was out answers unknown), any file probe and every timer. Nothing issued before it acts after it, through a thaw too, and the thaw attaches afresh.

import { describe, expect, it } from "vitest";
import {
  answer,
  diskState,
  edit,
  errorFrame,
  flushFrame,
  hello,
  live,
  peer,
  pushFailed,
  reply,
  resume,
  rig,
  settle,
  text,
  type,
} from "../../__tests__/replicaPump";

describe("a freeze", () => {
  it("fences the socket from before it: its frames change nothing after the thaw", () => {
    const t = rig();
    const s1 = live(t);
    t.pump.freeze();
    expect(s1.closed).toBe(true);
    t.pump.thaw();
    const s2 = t.net.socket;
    expect(s2).not.toBe(s1);
    s1.deliver(peer(1, { from: 1, insert: "!" }, 1));
    expect(text(t)).toBe("a");
    answer(t, s2);
    expect(t.pump.reading().status).toBe("saved");
  });

  it("answers a Save that was out as unknown, and its late reply applies nothing after the thaw", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    const call = t.net.sync;
    t.pump.freeze();
    expect(call.signal.aborted).toBe(true);
    expect(await saved).toBe("unknown");
    t.pump.thaw();
    reply(call, [hello(), resume(1), peer(1, { from: 1, insert: "!" }, 1), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)]);
    await settle();
    expect(text(t)).toBe("a");
    expect(t.host.r.base?.version).toBe(1);
  });

  it("aborts a file probe that is out, and its answer after the thaw marks nothing missing", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), errorFrame("attach-failed"));
    const probe = t.host.probes[0];
    t.pump.freeze();
    expect(probe.signal?.aborted).toBe(true);
    t.pump.thaw();
    expect(t.net.sockets).toHaveLength(2);
    probe.resolve("absent");
    await settle();
    expect(t.pump.reading().missing).toBe(false);
    expect(t.host.stores).toBe(0);
    expect(t.net.socket.closed).toBe(false);
  });

  it("holds no timer while frozen, whatever was armed before it", () => {
    const armed: [string, () => ReturnType<typeof rig>][] = [
      ["an unproved repair's retry", () => {
        const t = rig();
        t.host.maxEditableBytes = 4;
        t.host.spentOk = false;
        live(t);
        type(t, "xxxxxx");
        edit(t, { from: 1, to: 7, insert: "b" });
        expect(t.pump.reading().sizeBlocked).toBe("unproved-spent");
        return t;
      }],
      ["a push retry", () => {
        const t = rig();
        const s = live(t);
        type(t, "b");
        s.deliver(pushFailed(1));
        return t;
      }],
      ["a file probe's deadline", () => {
        const t = rig();
        t.pump.start();
        t.net.socket.deliver(hello(), errorFrame("attach-failed"));
        return t;
      }],
      ["a socket retry and the silence clock", () => {
        const t = rig();
        live(t);
        type(t, "b");
        t.net.socket.drop();
        return t;
      }],
    ];
    for (const [name, make] of armed) {
      const t = make();
      expect([name, t.clock.pending() > 0]).toEqual([name, true]);
      t.pump.freeze();
      expect([name, t.clock.pending()]).toEqual([name, 0]);
    }
  });

  it("keeps a record failure's retry deadline: the socket after the thaw pushes no sooner", () => {
    const t = rig();
    const s1 = live(t);
    type(t, "b");
    s1.deliver(pushFailed(1));
    t.clock.advance(100);
    t.pump.freeze();
    t.pump.thaw();
    const s2 = t.net.socket;
    answer(t, s2);
    expect(s2.pushes()).toHaveLength(0);
    t.clock.advance(149);
    expect(s2.pushes()).toHaveLength(0);
    t.clock.advance(1);
    expect(s2.lastPush().updates.map((u) => u.seq)).toEqual([1]);
  });

  it("drops an attachment a finished exchange proved: the first transport after the thaw attaches afresh before any push", async () => {
    const t = rig();
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
    reply(t.net.sync, [hello(), resume(1), ...diskState(), pushFailed(1)]);
    await settle();
    expect([t.host.r.attachedClient, t.pump.reading().status]).toEqual(["c1", "unsaved"]);
    t.pump.freeze();
    expect([t.host.r.attachedClient, t.pump.reading().status]).toEqual([null, "offline"]);
    // The record failure's deadline runs out while frozen.
    t.clock.advance(250);
    t.pump.thaw();
    expect([t.net.sockets.length, t.net.syncs.length]).toEqual([2, 2]);
    t.net.socket.drop();
    expect(t.net.syncs).toHaveLength(3);
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("sends nothing while frozen, whatever is typed, kicked, woken or saved", async () => {
    const t = rig();
    live(t);
    t.pump.freeze();
    type(t, "b");
    t.pump.kick();
    t.pump.wake({ gapMs: 60_000, suspended: true });
    expect(await t.pump.save()).toBe("unavailable");
    t.clock.advance(60_000);
    expect([t.net.sockets.length, t.net.syncs.length]).toEqual([1, 0]);
  });

  it("and a thaw are idempotent: one fresh attach after both, twice over", () => {
    const t = rig();
    live(t);
    t.pump.thaw();
    expect(t.net.sockets).toHaveLength(1);
    t.pump.freeze();
    t.pump.freeze();
    expect(t.net.sockets).toHaveLength(1);
    t.pump.thaw();
    t.pump.thaw();
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.socket.closed).toBe(false);
  });
});
