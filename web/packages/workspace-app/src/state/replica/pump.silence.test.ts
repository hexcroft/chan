import { describe, expect, it } from "vitest";
import {
  answer,
  hello,
  L1,
  live,
  pushFailed,
  reply,
  resume,
  rig,
  settle,
  type,
  type Rig,
} from "../../__tests__/replicaPump";

/// Two quiet sockets from a start with one edit typed at 0: at 8,000 ms the
/// sync route has taken over.
function twoQuietSockets(): Rig {
  const t = rig();
  t.pump.start();
  type(t, "b");
  t.clock.advance(4000);
  expect(t.net.sockets).toHaveLength(2);
  expect(t.net.syncs).toHaveLength(0);
  t.clock.advance(4000);
  return t;
}

describe("the silence clock", () => {
  it("retires a quiet socket at 4,000 ms of pending work, and not at 3,999", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const s1 = t.net.socket;
    t.clock.advance(3999);
    expect([t.net.sockets.length, s1.closed]).toEqual([1, false]);
    t.clock.advance(1);
    expect(s1.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.socket.query).toMatchObject({ client: "c1", version: 1 });
  });

  it("starts at the first pending work, before any frame and not at the dial", () => {
    const t = rig();
    t.pump.start();
    t.clock.advance(10_000);
    expect(t.net.sockets).toHaveLength(1);
    type(t, "b");
    t.clock.advance(3999);
    expect(t.net.sockets).toHaveLength(1);
    t.clock.advance(1);
    expect(t.net.sockets).toHaveLength(2);
  });

  it("is not restarted by typing", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    t.clock.advance(1000);
    type(t, "c");
    t.clock.advance(2000);
    type(t, "d");
    t.clock.advance(999);
    expect(s.closed).toBe(false);
    t.clock.advance(1);
    expect(s.closed).toBe(true);
  });

  it("stops during a push backoff the server answered, and starts again at the retried push", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    t.clock.advance(1000);
    s.deliver(pushFailed(1));
    t.clock.advance(250);
    expect(s.pushes()).toHaveLength(2);
    t.clock.advance(3999);
    expect(s.closed).toBe(false);
    t.clock.advance(1);
    expect(s.closed).toBe(true);
  });

  it("is not restarted by a socket closing or a new one dialing", () => {
    const t = rig();
    const s1 = live(t);
    type(t, "b");
    t.clock.advance(500);
    s1.drop();
    t.clock.advance(1000);
    const s2 = t.net.socket;
    expect(t.net.sockets).toHaveLength(2);
    t.clock.advance(2499);
    expect(s2.closed).toBe(false);
    t.clock.advance(1);
    expect(s2.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(3);
  });

  it("is restarted by every valid inbound frame", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    t.clock.advance(3000);
    s.deliver({ type: "cursor", id: 2, w: "w2", anchor: 0, head: 0, version: 1 });
    t.clock.advance(3999);
    expect(s.closed).toBe(false);
    t.clock.advance(1);
    expect(s.closed).toBe(true);
  });

  it("does not run without pending work", () => {
    const t = rig();
    const s = live(t);
    t.clock.advance(60_000);
    expect([s.closed, t.net.sockets.length]).toEqual([false, 1]);
  });

  it("keeps a socket through a push backoff the server answered", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    for (const delay of [250, 500, 1000, 2000, 4000, 4000, 4000]) {
      s.deliver(pushFailed(1));
      t.clock.advance(delay);
    }
    expect(s.closed).toBe(false);
    expect(s.pushes()).toHaveLength(8);
  });
});

describe("fallback to the sync route", () => {
  it("takes over after two quiet sockets in a row, attaching only", () => {
    const t = twoQuietSockets();
    expect(t.net.sockets.every((s) => s.closed)).toBe(true);
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.syncs).toHaveLength(1);
    expect(t.net.sync.body).toMatchObject({ client: "c1", epoch: L1, version: 1 });
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("takes over at once from a socket that closes before its hello", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.drop();
    expect(t.net.syncs).toHaveLength(1);
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("brings the socket back after the exchange, and a socket's answer starts the quiet count again", async () => {
    const t = twoQuietSockets();
    reply(t.net.sync, [hello(), resume(1)]);
    await settle();
    t.clock.advance(999);
    expect(t.net.sockets).toHaveLength(2);
    t.clock.advance(1);
    const s3 = t.net.socket;
    answer(t, s3);
    expect(s3.lastPush().updates.map((u) => u.seq)).toEqual([1]);
    // One quiet socket after a socket's answer dials a socket again.
    t.clock.advance(4000);
    expect(s3.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(4);
    expect(t.net.syncs).toHaveLength(1);
  });

  it("keeps counting quiet sockets across an exchange", async () => {
    const t = twoQuietSockets();
    reply(t.net.sync, [hello(), resume(1)]);
    await settle();
    t.clock.advance(1000);
    expect(t.net.sockets).toHaveLength(3);
    t.clock.advance(3000);
    expect(t.net.syncs).toHaveLength(2);
  });
});

describe("wake", () => {
  it("replaces the socket at once after a real gap, and keeps it after a short one", () => {
    const t = rig();
    const s1 = live(t);
    t.pump.wake({ gapMs: 3999, suspended: false });
    expect([s1.closed, t.net.sockets.length]).toEqual([false, 1]);
    t.pump.wake({ gapMs: 4000, suspended: false });
    expect(s1.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(2);
    const s2 = t.net.socket;
    t.pump.wake({ gapMs: 0, suspended: true });
    expect(s2.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(3);
  });

  it("dials without waiting out a backoff", () => {
    const t = rig();
    const s1 = live(t);
    s1.drop();
    expect(t.net.sockets).toHaveLength(1);
    t.pump.wake({ gapMs: 5000, suspended: false });
    expect(t.net.sockets).toHaveLength(2);
    t.clock.advance(1000);
    expect(t.net.sockets).toHaveLength(2);
  });

  it("does nothing once the host's binding is gone", () => {
    const t = rig();
    const s1 = live(t);
    t.host.bound = false;
    t.pump.wake({ gapMs: 60_000, suspended: true });
    expect(s1.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(1);
  });
});

describe("generations", () => {
  it("ignores a late close and late frames from a replaced socket", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const s1 = t.net.socket;
    t.pump.wake({ gapMs: 4000, suspended: false });
    const s2 = t.net.socket;
    s1.drop();
    expect(t.net.syncs).toHaveLength(0);
    expect([s2.closed, t.net.sockets.length]).toEqual([false, 2]);
    s1.deliver(hello(), resume(1));
    expect(s1.pushes()).toHaveLength(0);
    expect(t.host.r.attachedClient).toBeNull();
    answer(t, s2);
    expect(s2.pushes()).toHaveLength(1);
    s1.drop();
    expect(s2.closed).toBe(false);
  });

  it("ignores a retry timer from an attempt a wake replaced", () => {
    const t = rig();
    const s1 = live(t);
    s1.drop();
    t.pump.wake({ gapMs: 4000, suspended: false });
    const s2 = t.net.socket;
    t.clock.advance(1000);
    expect([t.net.sockets.length, s2.closed]).toEqual([2, false]);
  });
});
