import { ChangeSet } from "@codemirror/state";
import { describe, expect, it } from "vitest";
import {
  answer,
  errorFrame,
  flushFrame,
  hello,
  L1,
  land,
  live,
  peerEntry,
  pushFailed,
  resume,
  rig,
  settle,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import { SILENCE_MS } from "./pump";

/// From a start with one edit typed at 0, the first socket and both silent redials go quiet in turn: at 12,000 ms the sync route has taken over.
function quietUntilFallback(): Rig {
  const t = rig();
  t.pump.start();
  type(t, "b");
  t.clock.advance(8000);
  expect(t.net.sockets).toHaveLength(3);
  expect(t.net.syncs).toHaveLength(0);
  t.clock.advance(3999);
  expect(t.net.syncs).toHaveLength(0);
  t.clock.advance(1);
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

  it("never retires the socket a retry dials as the clock comes due: the clock starts again for it", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    // Each socket's attach is refused as it dials and the file check answers unknown at once, so the retries double from 1,000 ms.
    const refuse = async (): Promise<void> => {
      const n = t.host.probes.length;
      t.net.socket.deliver(hello(), errorFrame("attach-failed"));
      t.host.probes[n].resolve("unknown");
      await settle();
    };
    for (const delay of [1000, 2000, 4000]) {
      await refuse();
      t.clock.advance(delay);
    }
    // The refusal at 7,000 ms restarts the clock, which goes off with no socket out at 11,000 ms and is due again at 15,000 ms, as the 8,000 ms retry comes due.
    await refuse();
    expect([t.clock.now(), t.net.sockets.length]).toEqual([7000, 4]);
    t.clock.advance(7999);
    expect(t.net.sockets).toHaveLength(4);
    t.clock.advance(1);
    const retry = t.net.socket;
    expect([t.net.sockets.length, retry.closed]).toEqual([5, false]);
    t.clock.advance(SILENCE_MS - 1);
    expect([t.net.sockets.length, retry.closed]).toEqual([5, false]);
    t.clock.advance(1);
    expect([t.net.sockets.length, retry.closed]).toEqual([6, true]);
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
  it("takes over after two silent redials, when the third socket in a row goes quiet, attaching only", () => {
    const t = quietUntilFallback();
    expect(t.net.sockets.every((s) => s.closed)).toBe(true);
    expect(t.net.sockets).toHaveLength(3);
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

  it("brings the socket back in backoff after an exchange whose answer was lost, and a socket's answer starts the quiet count again", async () => {
    const t = quietUntilFallback();
    t.net.sync.resolve({ status: 503, body: null });
    await settle();
    t.clock.advance(999);
    expect(t.net.sockets).toHaveLength(3);
    t.clock.advance(1);
    const s4 = t.net.socket;
    answer(t, s4);
    expect(s4.lastPush().updates.map((u) => u.seq)).toEqual([1]);
    // One quiet socket after a socket's answer dials a socket again.
    t.clock.advance(4000);
    expect(s4.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(5);
    expect(t.net.syncs).toHaveLength(1);
  });

  it("keeps counting quiet sockets across an exchange: the next quiet one hands over at once", async () => {
    const t = quietUntilFallback();
    t.net.sync.resolve({ status: 503, body: null });
    await settle();
    t.clock.advance(1000);
    expect(t.net.sockets).toHaveLength(4);
    t.clock.advance(2999);
    expect(t.net.syncs).toHaveLength(1);
    t.clock.advance(1);
    expect(t.net.syncs).toHaveLength(2);
  });
});

describe("frames that do not restart the silence clock", () => {
  // Each arrives 1 ms before the clock that started at the first pending work runs out.
  const KEPT_OPEN: [string, unknown][] = [
    ["a cursor without its fields", { type: "cursor" }],
    ["a cursor with a negative offset", { type: "cursor", id: 2, w: "w2", anchor: -1, head: 0, version: 1 }],
    ["a cursor-gone without its id", { type: "cursor-gone" }],
    ["a frame of a type this page does not know", { type: "presence", id: 2 }],
  ];
  for (const [name, frame] of KEPT_OPEN) {
    it(`keeps no socket past the clock's 4,000 ms after ${name}`, () => {
      const t = rig();
      const s = live(t);
      type(t, "b");
      t.clock.advance(3999);
      s.deliver(frame);
      t.clock.advance(1);
      expect(s.closed).toBe(true);
    });
  }

  const ENDING: [string, unknown][] = [
    ["a flush whose dirty is not a boolean", { type: "flush", dirty: "no" }],
    ["a conflict without active", { type: "conflict" }],
    ["a closed with a numeric reason", { type: "closed", reason: 1 }],
    ["an error without its message", { type: "error", reason: "superseded" }],
    ["a push-ok without a version", { type: "push-ok", epoch: L1 }],
    ["a push-failed without its message", { type: "push-failed", version: 1, epoch: L1 }],
    ["a second hello", hello()],
    ["an error frame the engine is told of", errorFrame("superseded")],
    ["a closed frame", { type: "closed", reason: "idle" }],
  ];
  for (const [name, frame] of ENDING) {
    it(`keeps the clock running for the next socket past ${name}, which ends the attempt`, () => {
      const t = rig();
      const s1 = live(t);
      type(t, "b");
      t.clock.advance(3999);
      s1.deliver(frame);
      expect(s1.closed).toBe(true);
      // The clock that started at 0 ran out at 4,000 with no socket and runs again from there.
      t.clock.advance(1001);
      const s2 = t.net.socket;
      expect(s2).not.toBe(s1);
      t.clock.advance(2999);
      expect(s2.closed).toBe(false);
      t.clock.advance(1);
      expect(s2.closed).toBe(true);
    });
  }

  it("keeps the clock running for the socket dialed at once after a frame the engine refuses", () => {
    const t = rig();
    const s1 = live(t);
    type(t, "b");
    t.clock.advance(3999);
    // The own echo after a peer entry names a seq that is not the queue's head.
    const own = { clientID: "c1", seq: 2, changes: ChangeSet.of({ from: 2, insert: "b" }, 2).toJSON() };
    s1.deliver({ type: "updates", version: 1, epoch: L1, updates: [peerEntry(1, { from: 0, insert: "P" }), own] });
    expect(s1.closed).toBe(true);
    const s2 = t.net.socket;
    expect(s2.query.snapshot).toBe(1);
    t.clock.advance(1);
    expect(s2.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(3);
  });

  const OVERLAPPING: [string, unknown][] = [
    ["an entry without changes", { clientID: "p" }],
    ["an entry with fractional lengths", { clientID: "p", changes: [0.5, 1.5] }],
  ];
  for (const [name, entry] of OVERLAPPING) {
    it(`keeps the clock running for the socket dialed at once after a frame wholly at or below the head with ${name}`, () => {
      const t = rig();
      const s1 = live(t);
      type(t, "b");
      land(s1);
      type(t, "c");
      t.clock.advance(3999);
      s1.deliver({ type: "updates", version: 1, epoch: L1, updates: [entry] });
      expect(s1.closed).toBe(true);
      const s2 = t.net.socket;
      expect(s2.query.snapshot).toBe(1);
      t.clock.advance(1);
      expect(s2.closed).toBe(true);
      expect(t.net.sockets).toHaveLength(3);
    });
  }

  it("counts a flush frame that passed its guard", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    t.clock.advance(3999);
    s.deliver(flushFrame(true));
    t.clock.advance(3999);
    expect(s.closed).toBe(false);
    t.clock.advance(1);
    expect(s.closed).toBe(true);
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
