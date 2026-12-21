import { describe, expect, it } from "vitest";
import {
  echo,
  flushFrame,
  hello,
  holdsStop,
  L1,
  land,
  live,
  peer,
  peerEntry,
  pushFailed,
  pushOk,
  reply,
  resume,
  rig,
  seqs,
  sentPushes,
  settle,
  text,
  type,
  type Rig,
  type SyncCall,
} from "../../__tests__/replicaPump";
import { sha256Hex } from "./sha256";

/// One edit queued and a first socket that failed before its hello: the
/// sync route holds the attach.
function overSync(): Rig {
  const t = rig();
  t.pump.start();
  type(t, "b");
  t.net.socket.drop();
  expect(t.net.syncs).toHaveLength(1);
  return t;
}

/// The socket returns in backoff after an exchange ends.
function socketReturnsIn(t: Rig, ms: number): void {
  const before = t.net.sockets.length;
  t.clock.advance(ms - 1);
  expect(t.net.sockets).toHaveLength(before);
  t.clock.advance(1);
  expect(t.net.sockets).toHaveLength(before + 1);
}

describe("what an exchange carries", () => {
  it("attaches only when nothing proves the position, naming the caller, the base and S's hash", () => {
    const t = overSync();
    expect(t.net.sync.body).toEqual({ path: "n.md", w: "w1", client: "c1", epoch: L1, version: 1, base_sha256: sha256Hex("a") });
  });

  it("names the holder when the caller has one", () => {
    const t = rig();
    t.net.fields = { path: "d/n.md", w: "w9", h: "holder" };
    t.pump.start();
    t.net.socket.drop();
    expect(t.net.sync.body).toMatchObject({ path: "d/n.md", w: "w9", h: "holder", client: "c1" });
  });

  it("marks the prefix on the socket's attachment before attaching, and binds the request to the push's base", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(peer(1, { from: 0, insert: "P" }, 1), pushFailed(2));
    type(t, "c");
    void t.pump.save();
    const { body } = t.net.sync;
    expect(body.push?.updates.map((u) => u.seq)).toEqual([1, 2]);
    expect([body.push?.epoch, body.push?.version]).toEqual([L1, 2]);
    expect([body.epoch, body.version, body.base_sha256]).toEqual([L1, 2, sha256Hex("Pa")]);
    expect(body.snapshot).toBeUndefined();
    expect(t.host.r.held.get("c1")?.sentUpTo).toBe(2);
    expect([t.host.r.attachingClient, t.host.r.attachedClient]).toEqual(["c1", null]);
    expect(s.closed).toBe(true);
  });
});

describe("the reply", () => {
  it("steps the frames in order, over edits made while the request was out", async () => {
    const t = overSync();
    type(t, "c");
    reply(t.net.sync, [hello(), resume(1), peer(1, { from: 0, insert: "X" }, 1), peer(2, { from: 2, insert: "Y" }, 2)]);
    await settle();
    expect(text(t)).toBe("XaYbc");
    expect(t.host.r.base).toEqual({ epoch: L1, version: 3 });
    expect(seqs(t)).toEqual([1, 2]);
    // A complete answer leaves its attachment standing, proven.
    expect([t.host.r.attachingClient, t.host.r.attachedClient, t.host.r.lineageServer]).toEqual([null, "c1", true]);
    socketReturnsIn(t, 1000);
  });

  it("takes nothing from a reply that does not open with a hello", async () => {
    const t = overSync();
    reply(t.net.sync, [resume(1), hello(), peer(1, { from: 0, insert: "X" }, 1)]);
    await settle();
    expect(text(t)).toBe("ab");
    expect(t.host.r.stopped).toBeNull();
    socketReturnsIn(t, 1000);
  });

  it("settles a carried push by its echo and ok", async () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushFailed(1));
    void t.pump.save();
    const push = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), echo(push), pushOk(2), { type: "flush", dirty: false }]);
    await settle();
    expect(seqs(t)).toEqual([]);
    expect(t.pump.reading()).toMatchObject({ status: "saved", recordFailure: null });
  });
});

describe("statuses", () => {
  it("stops as older-server on 404", async () => {
    const t = overSync();
    t.net.sync.resolve({ status: 404, body: { error: "not found" } });
    await settle();
    holdsStop(t, "older-server", "ab");
  });

  for (const status of [400, 413, 415, 422]) {
    it(`latches a ${status} refusal and returns to the socket in backoff`, async () => {
      const t = overSync();
      t.net.sync.resolve({ status, body: { error: "refused" } });
      await settle();
      expect(t.pump.reading().exchangeRefused).toBe(status);
      expect(t.host.r.stopped).toBeNull();
      socketReturnsIn(t, 1000);
    });
  }

  for (const status of [401, 403]) {
    it(`sends nothing after ${status} until a wake`, async () => {
      const t = overSync();
      t.net.sync.resolve({ status, body: { error: "denied" } });
      await settle();
      expect(t.pump.reading().exchangeRefused).toBe(status);
      type(t, "c");
      t.clock.advance(60_000);
      expect([t.net.sockets.length, t.net.syncs.length]).toEqual([1, 1]);
      t.pump.wake({ gapMs: 0, suspended: false });
      expect(t.net.sockets).toHaveLength(2);
    });
  }

  it("clears a refusal on the next answered exchange", async () => {
    const t = overSync();
    t.net.sync.resolve({ status: 413, body: null });
    await settle();
    t.clock.advance(1000);
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1)]);
    await settle();
    expect(t.pump.reading().exchangeRefused).toBeNull();
  });

  const LOST: [string, (t: Rig) => void][] = [
    ["a 503", (t) => t.net.sync.resolve({ status: 503, body: { error: "busy" } })],
    ["a network failure", (t) => t.net.sync.reject(new TypeError("network"))],
    ["a malformed body", (t) => t.net.sync.resolve({ status: 200, body: { frame: [] } })],
    ["an unexpected status", (t) => t.net.sync.resolve({ status: 500, body: null })],
  ];
  for (const [name, lose] of LOST) {
    it(`detaches on ${name} and returns to the socket in backoff`, async () => {
      const t = overSync();
      lose(t);
      await settle();
      expect([t.host.r.attachingClient, t.host.r.stopped, t.pump.reading().exchangeRefused]).toEqual([null, null, null]);
      expect(seqs(t)).toEqual([1]);
      socketReturnsIn(t, 1000);
    });
  }

  it("aborts at the timeout, returns to the socket, and takes nothing from a reply after it", async () => {
    const t = overSync();
    const late = t.net.sync;
    t.clock.advance(7999);
    expect(late.signal.aborted).toBe(false);
    t.clock.advance(1);
    expect(late.signal.aborted).toBe(true);
    expect(t.host.r.attachingClient).toBeNull();
    reply(late, [hello(), resume(1), peer(1, { from: 0, insert: "X" }, 1)]);
    await settle();
    expect(text(t)).toBe("ab");
    socketReturnsIn(t, 1000);
  });
});

describe("a reply overtaken", () => {
  const OVERTAKE: [string, (t: Rig) => void][] = [
    ["retirement", (t) => t.pump.retire()],
    ["a freeze", (t) => t.pump.freeze()],
    ["a newer attempt", (t) => t.pump.wake({ gapMs: 4000, suspended: false })],
    ["a lost binding", (t) => {
      t.host.bound = false;
    }],
  ];
  for (const [name, overtake] of OVERTAKE) {
    it(`by ${name} updates nothing`, async () => {
      const t = overSync();
      const call = t.net.sync;
      const before = t.host.r;
      overtake(t);
      reply(call, [hello(["durable-ack"]), resume(1)]);
      await settle();
      expect(t.host.r.stopped).toBeNull();
      expect(t.host.r.base).toEqual(before.base);
      expect(text(t)).toBe("ab");
    });
  }

  it("by a raised barrier fences the exchange and takes nothing", async () => {
    const t = overSync();
    const call = t.net.sync;
    t.host.barrier = true;
    reply(call, [hello(["durable-ack"]), resume(1)]);
    await settle();
    expect(t.host.r.stopped).toBeNull();
    expect(call.signal.aborted).toBe(true);
    t.clock.advance(60_000);
    expect([t.net.sockets.length, t.net.syncs.length]).toEqual([1, 1]);
    t.host.barrier = false;
    t.pump.kick();
    expect(t.net.sockets).toHaveLength(2);
  });
});

/// `b` typed, no socket ever opening, and a first exchange whose complete
/// answer at head (a peer moved it to version 2) proves the attachment.
async function provenOverSync(): Promise<Rig> {
  const t = overSync();
  expect(t.net.sync.body.push).toBeUndefined();
  reply(t.net.sync, [hello(), resume(1, L1, [peerEntry(1, { from: 0, insert: "P" })])]);
  await settle();
  expect([t.host.r.attachedClient, t.host.r.base]).toEqual(["c1", { epoch: L1, version: 2 }]);
  return t;
}

/// The socket retry comes due after `ms` and fails before its hello, so the
/// next exchange starts.
function nextExchange(t: Rig, ms: number): SyncCall {
  const [sockets, syncs] = [t.net.sockets.length, t.net.syncs.length];
  t.clock.advance(ms);
  expect(t.net.sockets).toHaveLength(sockets + 1);
  t.net.socket.drop();
  expect(t.net.syncs).toHaveLength(syncs + 1);
  return t.net.sync;
}

describe("progress without a socket", () => {
  it("lands an edit through the next exchange, carrying the prefix from the proven attachment at its base", async () => {
    const t = await provenOverSync();
    const call = nextExchange(t, 1000);
    const push = call.body.push!;
    expect(push.updates.map((u) => u.seq)).toEqual([1]);
    expect([call.body.epoch, call.body.version, push.epoch, push.version]).toEqual([L1, 2, L1, 2]);
    expect(call.body.base_sha256).toBe(sha256Hex("Pa"));
    reply(call, [hello(), resume(2), echo(push), pushOk(3)]);
    await settle();
    expect([seqs(t), text(t), t.pump.reading().status]).toEqual([[], "Pab", "saved"]);
  });

  const DOUBTFUL: [string, (t: Rig, c: SyncCall) => void][] = [
    ["a 503", (_t, c) => c.resolve({ status: 503, body: null })],
    ["the timeout", (t) => t.clock.advance(8000)],
    ["a network failure", (_t, c) => c.reject(new TypeError("network"))],
    ["a reply that leaves its push unanswered", (_t, c) => reply(c, [hello(), resume(2)])],
  ];
  for (const [name, lose] of DOUBTFUL) {
    it(`attaches only after ${name} on a carrying exchange`, async () => {
      const t = await provenOverSync();
      const carrying = nextExchange(t, 1000);
      expect(carrying.body.push).toBeDefined();
      lose(t, carrying);
      await settle();
      expect(t.host.r.attachedClient).toBeNull();
      const next = nextExchange(t, 2000);
      expect(next.body.push).toBeUndefined();
      expect(t.host.r.held.get("c1")?.sentUpTo).toBe(1);
    });
  }

  it("attaches only after a reply cut short by a frame, even with its push answered", async () => {
    const t = await provenOverSync();
    const carrying = nextExchange(t, 1000);
    type(t, "c");
    reply(carrying, [hello(), resume(2), echo(carrying.body.push!), pushOk(3), { type: "closed", reason: "idle" }]);
    await settle();
    expect(seqs(t)).toEqual([2]);
    expect(nextExchange(t, 2000).body.push).toBeUndefined();
  });

  it("attaches only after a socket push was lost with its socket", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.drop();
    t.clock.advance(1000);
    t.net.socket.drop();
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("drops the proof at a socket's hello: a later exchange attaches only", async () => {
    const t = await provenOverSync();
    t.clock.advance(1000);
    expect(t.host.r.attachedClient).toBe("c1");
    t.net.socket.deliver(hello());
    expect(t.host.r.attachedClient).toBeNull();
    t.net.socket.drop();
    expect(nextExchange(t, 2000).body.push).toBeUndefined();
  });

  it("hands over to a returning socket, which pushes what is left once", async () => {
    const t = await provenOverSync();
    t.clock.advance(1000);
    const s = t.net.socket;
    s.deliver(hello(), resume(2));
    expect(s.lastPush()).toMatchObject({ version: 2, updates: [{ seq: 1 }] });
    land(s);
    expect([sentPushes(t), t.net.syncs.filter((c) => c.body.push !== undefined).length]).toEqual([1, 0]);
    expect(t.pump.reading().status).toBe("saved");
  });

  it("pushes nothing again over a returning socket that an exchange already landed", async () => {
    const t = await provenOverSync();
    const call = nextExchange(t, 1000);
    reply(call, [hello(), resume(2), echo(call.body.push!), pushOk(3), flushFrame(false)]);
    await settle();
    t.clock.advance(2000);
    t.net.socket.deliver(hello(), resume(3));
    expect(sentPushes(t)).toBe(0);
    expect(t.pump.reading().status).toBe("saved");
  });
});
