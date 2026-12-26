import { describe, expect, it } from "vitest";
import {
  answer,
  echo,
  errorFrame,
  flushFrame,
  hello,
  L2,
  live,
  peer,
  pushFailed,
  pushOk,
  pushStale,
  reply,
  resume,
  rig,
  saveTyping,
  seqs,
  settle,
  snapshot,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import type { SaveResult } from "./pump";
import type { PushFrame } from "./wire";

/// A live socket and `b` handed over at the Save's drain, so the slot is free and the edit queued: the Save carries it as its prefix.
function savingPrefix(): { t: Rig; saved: Promise<SaveResult>; push: PushFrame } {
  const t = rig();
  live(t);
  const saved = saveTyping(t, "b");
  const push = t.net.sync.body.push!;
  expect(push.updates.map((u) => u.seq)).toEqual([1]);
  return { t, saved, push };
}

async function answered(t: Rig, frames: unknown[], saved: Promise<SaveResult>): Promise<SaveResult> {
  reply(t.net.sync, frames);
  await settle();
  return saved;
}

/// A resume's own state, as the server follows every resume with it.
const STATE = [{ type: "conflict", active: false }, flushFrame(false)];

describe("what a Save sends", () => {
  it("drains input first and carries the prefix from a live socket's attachment, asking for a flush", () => {
    const t = rig();
    const s = live(t);
    let drained = false;
    t.host.onDrain = () => {
      if (drained) return;
      drained = true;
      type(t, "d");
    };
    void t.pump.save();
    expect(s.pushes()).toHaveLength(0);
    expect(s.closed).toBe(true);
    expect(t.net.sync.body.flush).toBe(true);
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
    expect(text(t)).toBe("ad");
  });

  it("attaches only while a socket push is in flight, or with no live socket", () => {
    const inFlight = rig();
    live(inFlight);
    type(inFlight, "b");
    void inFlight.pump.save();
    expect(inFlight.net.sync.body).toMatchObject({ flush: true, version: 1 });
    expect(inFlight.net.sync.body.push).toBeUndefined();

    const dialing = rig();
    dialing.pump.start();
    type(dialing, "b");
    void dialing.pump.save();
    expect(dialing.net.sync.body.flush).toBe(true);
    expect(dialing.net.sync.body.push).toBeUndefined();
  });

  it("asks for a flush on a saved replica too", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    expect(t.net.sync.body).toMatchObject({ flush: true });
    expect(t.net.sync.body.push).toBeUndefined();
    expect(await answered(t, [hello(), resume(1), ...STATE, flushFrame(false)], saved)).toBe("saved");
  });
});

describe("a Save's final flush", () => {
  it("is not the resume's own flush state: an attach-only reply that ends there is unknown", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    expect(await answered(t, [hello(), resume(1), ...STATE], saved)).toBe("unknown");
  });

  it("is the flush after the resume's own state, and the last of several after it", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    const frames = [hello(), resume(1), ...STATE, flushFrame(true, "EIO"), flushFrame(false)];
    expect(await answered(t, frames, saved)).toBe("saved");
    expect(t.pump.reading().flushError).toBeNull();
  });

  it("comes after the reply to the push it carried: a clean flush before that reply is not it", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, echo(push), pushOk(2)], saved)).toBe("unknown");
  });

  it("is unknown, not a flush error, when the reply stops before the push's reply, whatever flush came first", async () => {
    const { t, saved } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, flushFrame(true, "EIO")], saved)).toBe("unknown");
    expect(t.pump.reading().flushError).toBe("EIO");
  });

  it("is the reply's last frame: one that a later frame follows does not count", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    expect(await answered(t, [hello(), resume(1), ...STATE, flushFrame(false), peer(1, { from: 1, insert: "!" }, 1)], saved))
      .toBe("unknown");
  });

  it("after a reset needs no state before it: the first flush after the snapshot is the final one", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    expect(await answered(t, [hello(), snapshot("a", 1, "gap", 0), flushFrame(true)], saved)).toBe("unproved-concurrent-activity");
  });

  it("is not the flush error the server restates after an answer: a reply that ends there is unknown and proves nothing", async () => {
    for (const answer of [[resume(1), ...STATE], [snapshot("a", 1, "gap", 0)]]) {
      const t = rig();
      live(t);
      const saved = t.pump.save();
      expect(await answered(t, [hello(), ...answer, flushFrame(true, "EIO")], saved)).toBe("unknown");
      expect([t.host.r.attachedClient, t.pump.reading().flushError]).toEqual([null, "EIO"]);
    }
    const t = rig();
    live(t);
    const saved = t.pump.save();
    expect(await answered(t, [hello(), resume(1), ...STATE, flushFrame(true, "EIO"), flushFrame(true, "EIO")], saved)).toBe("flush-error");
  });

  it("needs the resume's own disk state before the push's reply: without it a carrying Save is unknown, keeping the echo it read", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), { type: "conflict", active: false }, echo(push), pushOk(2), flushFrame(false)], saved))
      .toBe("unknown");
    expect([t.host.r.attachedClient, t.host.r.base?.version, seqs(t)]).toEqual([null, 2, []]);
    t.net.socket.drop();
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("needs the resume's conflict state before its flush state: without it a carrying Save is unknown and proves nothing, keeping the echo it read", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), flushFrame(false), echo(push), pushOk(2), flushFrame(false)], saved)).toBe("unknown");
    expect([t.host.r.attachedClient, seqs(t)]).toEqual([null, []]);
  });

  it("takes no restated flush error for the resume's ordinary flush state: a carrying Save is unknown and proves nothing", async () => {
    const { t, saved, push } = savingPrefix();
    const frames = [hello(), resume(1), { type: "conflict", active: false }, flushFrame(true, "EIO"), echo(push), pushOk(2), flushFrame(false)];
    expect(await answered(t, frames, saved)).toBe("unknown");
    expect([t.host.r.attachedClient, seqs(t)]).toEqual([null, []]);
  });

  it("refuses a push-failed ahead of the resume's own state before it latches or holds anything", async () => {
    const { t, saved } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), pushFailed(1, "quota")], saved)).toBe("unknown");
    expect([t.pump.reading().recordFailure, t.host.r.attachedClient]).toEqual([null, null]);
    // The push goes again on the next socket at once: no retry deadline holds it.
    expect(answer(t).pushes().map((p) => p.updates.map((u) => u.seq))).toEqual([[1]]);
  });

  it("refuses a push-stale ahead of the resume's own state before it paces anything", async () => {
    const { t, saved } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), pushStale(1)], saved)).toBe("unknown");
    const s = answer(t);
    expect(s.pushes()).toHaveLength(1);
    // The first stale at this head sends again at once: the one ahead of the state named no head.
    s.deliver(pushStale(1));
    expect(s.pushes()).toHaveLength(2);
  });

  const UNSAFE = Number.MAX_SAFE_INTEGER + 1;
  const UNSAFE_REPLIES = [["push-ok", pushOk(UNSAFE)], ["push-stale", pushStale(UNSAFE)], ["push-failed", pushFailed(UNSAFE)]] as const;
  for (const [kind, unsafe] of UNSAFE_REPLIES) {
    it(`refuses a ${kind} at a position no page can name ahead of the resume's own state as any reply ahead of it: a carrying Save is unknown and keeps the echo it read, with no stop`, async () => {
      const { t, saved, push } = savingPrefix();
      expect(await answered(t, [hello(), resume(1), echo(push), unsafe, ...STATE, flushFrame(false)], saved)).toBe("unknown");
      expect([t.pump.reading().stop, t.host.r.attachedClient, t.host.r.base?.version, seqs(t)]).toEqual([null, null, 2, []]);
    });

    it(`stops as version-overflow on a ${kind} at a position no page can name after the resume's own state`, async () => {
      const { t, saved, push } = savingPrefix();
      expect(await answered(t, [hello(), resume(1), ...STATE, echo(push), unsafe, flushFrame(false)], saved)).toBe("stopped");
      expect([t.pump.reading().stop, t.host.r.stopped]).toEqual(["version-overflow", "version-overflow"]);
    });
  }

  it("missing, leaves no attachment proven: the next exchange attaches only", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, echo(push), pushOk(2)], saved)).toBe("unknown");
    expect(t.host.r.attachedClient).toBeNull();
    type(t, "c");
    t.net.socket.drop();
    expect(t.net.syncs).toHaveLength(2);
    expect(t.net.sync.body.push).toBeUndefined();
    expect(t.net.sync.body.flush).toBeUndefined();
  });
});

describe("a Save's result comes from its own exchange", () => {
  it("is saved with settled work and a clean final flush", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, echo(push), pushOk(2), flushFrame(false)], saved)).toBe("saved");
    expect(t.pump.reading()).toMatchObject({ status: "saved", recordFailure: null });
  });

  it("is unproved concurrent activity on a dirty final flush without an error, and latches no failure", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, echo(push), pushOk(2), flushFrame(true)], saved))
      .toBe("unproved-concurrent-activity");
    expect(t.pump.reading()).toMatchObject({ status: "saved", flushError: null });
  });

  it("is record-failed on push-failed, which latches", async () => {
    const { t, saved } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, pushFailed(1, "quota")], saved)).toBe("record-failed");
    expect(t.pump.reading().recordFailure).toBe("quota");
    expect(seqs(t)).toEqual([1]);
  });

  it("is whole on push-failed with no final flush, which the failure suppresses: the attachment stays proven and the sync route leads", async () => {
    const { t, saved } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, pushFailed(1, "quota")], saved)).toBe("record-failed");
    expect([t.host.r.attachedClient, t.pump.reading().status]).toEqual(["c1", "unsaved"]);
  });

  it("is flush-error on a final flush with an error, which latches apart from any record failure", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, echo(push), pushOk(2), flushFrame(true, "EIO")], saved)).toBe("flush-error");
    expect(t.pump.reading()).toMatchObject({ flushError: "EIO", recordFailure: null, status: "unsaved" });
  });

  it("is flush-error on a final flush with an error that the session's close ends the reply behind", async () => {
    const { t, saved, push } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, echo(push), pushOk(2), flushFrame(true, "EIO"), { type: "closed" }], saved)).toBe("flush-error");
  });

  // Green at both: a frame read after the flush, the reply going on, makes it no final flush, an error included.
  it("is unknown on a final flush with an error that a later frame follows in a reply that goes on to its end", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    const frames = [hello(), resume(1), ...STATE, flushFrame(true, "EIO"), flushFrame(true, "EIO"), peer(1, { from: 1, insert: "!" }, 1)];
    expect(await answered(t, frames, saved)).toBe("unknown");
  });

  it("reads only the final flush: an earlier error flush followed by a clean one is saved", async () => {
    const { t, saved, push } = savingPrefix();
    const frames = [hello(), resume(1), ...STATE, flushFrame(true, "EIO"), echo(push), pushOk(2), flushFrame(false)];
    expect(await answered(t, frames, saved)).toBe("saved");
    expect(t.pump.reading().flushError).toBeNull();
  });

  it("is saved when a reset skips the carried push and its receipt settles the work", async () => {
    const { t, saved } = savingPrefix();
    expect(await answered(t, [hello(), snapshot("ab", 2, "gap", 1), flushFrame(false)], saved)).toBe("saved");
    expect(seqs(t)).toEqual([]);
    expect(t.host.r.held.get("c1")?.landedUpTo).toBe(1);
  });

  it("is unsettled when a stale push leaves the work queued", async () => {
    const { t, saved } = savingPrefix();
    expect(await answered(t, [hello(), resume(1), ...STATE, pushStale(1), flushFrame(false)], saved)).toBe("unsettled");
    expect(seqs(t)).toEqual([1]);
  });

  it("is unknown when the reply stops before its final flush or its push answer", async () => {
    const a = savingPrefix();
    expect(await answered(a.t, [hello(), resume(1), ...STATE, echo(a.push), pushOk(2)], a.saved)).toBe("unknown");
    const b = savingPrefix();
    expect(await answered(b.t, [hello(), resume(1), flushFrame(false)], b.saved)).toBe("unknown");
  });

  const LOST: [string, (t: Rig) => void][] = [
    ["a 503", (t) => t.net.sync.resolve({ status: 503, body: null })],
    ["a malformed body", (t) => t.net.sync.resolve({ status: 200, body: [] })],
    ["a network failure", (t) => t.net.sync.reject(new TypeError("network"))],
    ["the timeout", (t) => t.clock.advance(8000)],
  ];
  for (const [name, lose] of LOST) {
    it(`is unknown on ${name}`, async () => {
      const { t, saved } = savingPrefix();
      lose(t);
      await settle();
      expect(await saved).toBe("unknown");
    });
  }

  it("is blocked when the answer asks", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const saved = t.pump.save();
    expect(await answered(t, [hello(), snapshot("z", 4, "lineage", 0, {}, L2), flushFrame(false)], saved)).toBe("blocked");
    expect(t.host.r.question?.why).toBe("lineage");
  });

  it("is stopped on 404 and on a stop frame, unknown on removed, which starts the check, refused on 400", async () => {
    const a = savingPrefix();
    a.t.net.sync.resolve({ status: 404, body: null });
    await settle();
    expect(await a.saved).toBe("stopped");
    const b = savingPrefix();
    expect(await answered(b.t, [hello(), resume(1), errorFrame("version-overflow")], b.saved)).toBe("stopped");
    const c = savingPrefix();
    expect(await answered(c.t, [hello(), resume(1), { type: "removed" }], c.saved)).toBe("unknown");
    expect(c.t.pump.reading()).toMatchObject({ missing: false, checking: true, unchecked: true });
    const d = savingPrefix();
    d.t.net.sync.resolve({ status: 400, body: null });
    await settle();
    expect(await d.saved).toBe("refused");
  });

  it("is unavailable behind the close barrier, sending nothing", async () => {
    const t = rig();
    live(t);
    t.host.barrier = true;
    expect(await t.pump.save()).toBe("unavailable");
    expect(t.net.syncs).toHaveLength(0);
  });

  it("is stopped on a stopped pump, sending nothing", async () => {
    const t = rig();
    t.pump.start();
    t.net.socket.deliver(hello([]));
    expect(await t.pump.save()).toBe("stopped");
    expect(t.net.syncs).toHaveLength(0);
  });
});

describe("Saves in a row", () => {
  it("gives a Save asked after the first went out an exchange of its own, after that one", async () => {
    const t = rig();
    live(t);
    const first = t.pump.save();
    expect(t.net.syncs).toHaveLength(1);
    const second = t.pump.save();
    expect(second).not.toBe(first);
    expect(t.net.syncs).toHaveLength(1);
    reply(t.net.syncs[0], [hello(), resume(1), ...STATE, flushFrame(false)]);
    await settle();
    expect(await first).toBe("saved");
    expect(t.net.syncs).toHaveLength(2);
    // No socket dials between the two.
    expect(t.net.sockets).toHaveLength(1);
    expect(t.net.sync.body.flush).toBe(true);
    reply(t.net.syncs[1], [hello(), resume(1), ...STATE, flushFrame(true)]);
    await settle();
    expect(await second).toBe("unproved-concurrent-activity");
    expect(t.net.sockets).toHaveLength(2);
  });

  it("tells each call once the exchange that answers it goes out, a call that joined the waiting Save included, and tells a Save a frozen pump answers that nothing went", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.drop();
    const first = { sent: false };
    const joined = { sent: false };
    void t.pump.save(first);
    void t.pump.save(joined);
    const waiting = { first: first.sent, joined: joined.sent, syncs: t.net.syncs.length };
    reply(t.net.syncs[0], [hello(), resume(1), ...STATE]);
    await settle();
    const dispatched = { first: first.sent, joined: joined.sent, syncs: t.net.syncs.length };
    t.pump.freeze();
    const frozen = { sent: false };
    const result = await t.pump.save(frozen);

    expect({ waiting, dispatched, frozen: { sent: frozen.sent, result, syncs: t.net.syncs.length } }).toEqual({
      waiting: { first: false, joined: false, syncs: 1 },
      dispatched: { first: true, joined: true, syncs: 2 },
      frozen: { sent: false, result: "unavailable", syncs: 2 },
    });
  });

  it("reads unsaved, not offline, while its own exchange is out, and saved once it answers", async () => {
    const t = rig();
    live(t);
    const seen: string[] = [];
    t.host.changed = () => seen.push(t.pump.reading().status);
    const saved = t.pump.save();
    expect(t.pump.reading().status).toBe("unsaved");
    t.clock.advance(7999);
    expect(t.pump.reading().status).toBe("unsaved");
    expect(await answered(t, [hello(), resume(1), ...STATE, flushFrame(false)], saved)).toBe("saved");
    expect(seen).toEqual(["unsaved", "saved"]);
  });
});

describe("after a Save", () => {
  it("dials the socket again at once, whatever the result", async () => {
    for (const frames of [[hello(), resume(1), flushFrame(false)], [hello(), resume(1), ...STATE, pushFailed(1)]]) {
      const { t, saved } = savingPrefix();
      const before = t.net.sockets.length;
      await answered(t, frames, saved);
      expect(t.net.sockets).toHaveLength(before + 1);
    }
  });

  it("joins Saves made before dispatch, dispatches once no exchange is in flight, and carries the prefix the exchange before proved", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.drop();
    expect(t.net.syncs).toHaveLength(1);
    const first = t.pump.save();
    const second = t.pump.save();
    expect(second).toBe(first);
    expect(t.net.syncs).toHaveLength(1);
    reply(t.net.syncs[0], [hello(), resume(1), ...STATE]);
    await settle();
    expect(t.net.syncs).toHaveLength(2);
    const { body } = t.net.sync;
    expect(body.flush).toBe(true);
    expect(body.push?.updates.map((u) => u.seq)).toEqual([1]);
    reply(t.net.sync, [hello(), resume(1), ...STATE, echo(body.push!), pushOk(2), flushFrame(false)]);
    await settle();
    expect(await first).toBe("saved");
  });

  it("ignores the reply of a Save its pump retired", async () => {
    const { t, saved, push } = savingPrefix();
    const call = t.net.sync;
    t.pump.retire();
    expect(await saved).toBe("unknown");
    reply(call, [hello(), resume(1), ...STATE, echo(push), pushOk(2), flushFrame(false)]);
    await settle();
    expect(seqs(t)).toEqual([1]);
  });

  it("answers unknown when a wake replaces its exchange", async () => {
    const { t, saved } = savingPrefix();
    t.pump.wake({ gapMs: 5000, suspended: false });
    expect(await saved).toBe("unknown");
  });
});
