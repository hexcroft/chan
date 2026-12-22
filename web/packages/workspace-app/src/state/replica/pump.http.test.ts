import { describe, expect, it } from "vitest";
import {
  answer,
  diskState,
  echo,
  edit,
  flushFrame,
  hello,
  holdsStop,
  L1,
  L2,
  land,
  live,
  peer,
  peerEntry,
  pushFailed,
  pushOk,
  reply,
  resume,
  pushStale,
  rig,
  saveTyping,
  seqs,
  sentPushes,
  settle,
  snapshot,
  text,
  type,
  type Rig,
  type SyncCall,
} from "../../__tests__/replicaPump";
import { sha256Hex } from "./sha256";

/// One edit queued and a first socket that failed before its hello: the sync route holds the attach.
function overSync(): Rig {
  const t = rig();
  t.pump.start();
  type(t, "b");
  t.net.socket.drop();
  expect(t.net.syncs).toHaveLength(1);
  return t;
}

/// A first socket that failed before its hello, an exchange answered whole, and `b` carried by the next exchange, which the server refuses as too large: the socket's retry comes due at 1,000 ms.
async function refusedCarry(): Promise<Rig> {
  const t = rig();
  t.pump.start();
  t.net.socket.drop();
  reply(t.net.sync, [hello(), resume(1), ...diskState()]);
  await settle();
  type(t, "b");
  expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
  t.net.sync.resolve({ status: 413, body: null });
  await settle();
  expect(t.pump.reading().exchangeRefused).toBe(413);
  return t;
}

/// A live socket and `b` carried by a Save the server refuses as too large, then the socket dialed after it failing before its hello: the sync route takes the next attach, which carries nothing.
async function refusedSave(): Promise<Rig> {
  const t = rig();
  live(t);
  const saved = saveTyping(t, "b");
  t.net.sync.resolve({ status: 413, body: null });
  expect(await saved).toBe("refused");
  t.net.socket.drop();
  expect(t.net.sync.body.push).toBeUndefined();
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
    s.deliver(peer(1, { from: 0, insert: "P" }, 1));
    t.host.onDrain = () => {
      t.host.onDrain = null;
      type(t, "b");
      type(t, "c");
    };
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
    reply(t.net.sync, [hello(), resume(1), ...diskState(), peer(1, { from: 0, insert: "X" }, 1), peer(2, { from: 2, insert: "Y" }, 2)]);
    await settle();
    expect(text(t)).toBe("XaYbc");
    expect(t.host.r.base).toEqual({ epoch: L1, version: 3 });
    expect(seqs(t)).toEqual([1, 2]);
    // A complete answer leaves its attachment standing, proven: the next exchange carries both edits from it at once.
    expect(t.net.syncs).toHaveLength(2);
    expect(t.net.sync.body.push).toMatchObject({ version: 3, updates: [{ seq: 1 }, { seq: 2 }] });
    expect(t.host.r.held.get("c1")?.sentUpTo).toBe(2);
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
    live(t);
    void saveTyping(t, "b");
    const push = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(push), pushOk(2), { type: "flush", dirty: false }]);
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

  it("sends a refused carry again only on an explicit Save: exchanges that carry nothing neither repeat it nor lift the refusal", async () => {
    const t = rig();
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
    t.net.sync.resolve({ status: 413, body: { error: "too large" } });
    await settle();
    // Every socket fails before its hello, so the sync route takes each attach, and answers it whole.
    for (let round = 0; round < 4; round += 1) {
      const n = t.net.syncs.length;
      for (let ms = 0; ms < 30_000 && t.net.syncs.length === n; ms += 10) {
        t.clock.advance(10);
        for (const s of t.net.sockets) if (!s.closed) s.drop();
      }
      const call = t.net.sync;
      expect([round, t.net.syncs.length, call.body.push]).toEqual([round, n + 1, undefined]);
      reply(call, [hello(), resume(1), ...diskState()]);
      await settle();
      expect([round, t.pump.reading().exchangeRefused]).toEqual([round, 413]);
    }
    expect(t.net.syncs.filter((c) => c.body.push !== undefined)).toHaveLength(1);
    const saved = t.pump.save();
    const push = t.net.sync.body.push!;
    expect(push.updates.map((u) => u.seq)).toEqual([1]);
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(push), pushOk(2), flushFrame(false)]);
    await settle();
    expect(await saved).toBe("saved");
    expect(t.pump.reading().exchangeRefused).toBeNull();
  });

  it("lifts a denial on the next answered exchange after a wake, though the refusal before it was of a carry", async () => {
    const t = rig();
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    t.net.sync.resolve({ status: 413, body: null });
    await settle();
    socketFailsThenExchange(t).resolve({ status: 401, body: null });
    await settle();
    expect(t.pump.reading().exchangeRefused).toBe(401);
    t.pump.wake({ gapMs: 0, suspended: false });
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.pump.reading().exchangeRefused).toBeNull();
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
  });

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

  it("lifts a refused carry once its work lands over a socket, and carries the next edit over the sync route at once", async () => {
    const t = await refusedCarry();
    t.clock.advance(1000);
    land(answer(t));
    expect([seqs(t), t.pump.reading().status, t.pump.reading().exchangeRefused]).toEqual([[], "saved", null]);
    t.net.socket.drop();
    t.clock.advance(1000);
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(2), ...diskState()]);
    await settle();
    type(t, "c");
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([2]);
  });

  it("lifts a refused carry once the refused run lands, though a later edit is still queued", async () => {
    const t = await refusedCarry();
    t.clock.advance(1000);
    const s = answer(t);
    type(t, "c");
    land(s);
    expect([seqs(t), s.lastPush().updates.map((u) => u.seq), t.pump.reading().exchangeRefused]).toEqual([[2], [2], null]);
  });

  it("lifts a refused carry once a reset's receipt settles its work, and carries the edit queued behind it at once", async () => {
    const t = await refusedCarry();
    type(t, "c");
    t.clock.advance(1000);
    t.net.socket.drop();
    expect(t.net.sync.body.push).toBeUndefined();
    reply(t.net.sync, [hello(), snapshot("ab", 2, "gap", 1)]);
    await settle();
    expect([seqs(t), t.pump.reading().exchangeRefused]).toEqual([[2], null]);
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([2]);
  });

  it("lifts a refused carry on a Save answered whole, though the Save carried none of the refused work", async () => {
    const t = await refusedCarry();
    t.clock.advance(1000);
    expect(answer(t).pushes()).toHaveLength(1);
    const saved = t.pump.save();
    expect(t.net.sync.body.push).toBeUndefined();
    reply(t.net.sync, [hello(), resume(1), ...diskState(), flushFrame(false)]);
    await settle();
    expect([await saved, seqs(t), t.pump.reading().exchangeRefused]).toEqual(["unsettled", [1], null]);
  });

  it("keeps a refused push refused through an attach-only exchange refused after it: the next answered attach neither lifts it nor sends the run again", async () => {
    const t = await refusedSave();
    t.net.sync.resolve({ status: 400, body: null });
    await settle();
    t.clock.advance(2000);
    t.net.socket.drop();
    expect(t.net.sync.body.push).toBeUndefined();
    const n = t.net.syncs.length;
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect([t.net.syncs.length, t.pump.reading().exchangeRefused, seqs(t)]).toEqual([n, 413, [1]]);
  });

  it("keeps a refused push refused through a carrying Save whose reply stops before the push's answer: the Save is unknown and the run stays queued, sent by no later exchange", async () => {
    const t = await refusedSave();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.pump.reading().exchangeRefused).toBe(413);
    const saved = t.pump.save();
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    expect(await saved).toBe("unknown");
    expect([t.pump.reading().exchangeRefused, seqs(t)]).toEqual([413, [1]]);
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.net.syncs.filter((c) => c.body.push !== undefined)).toHaveLength(2);
  });

  it("keeps a refused push refused through a carrying Save answered push-failed and then cut short, however many frames follow the cut", async () => {
    for (const trailing of [1, 2]) {
      const t = await refusedSave();
      reply(t.net.sync, [hello(), resume(1), ...diskState()]);
      await settle();
      const saved = t.pump.save();
      expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
      const closed = Array.from({ length: trailing }, () => ({ type: "closed" }));
      reply(t.net.sync, [hello(), resume(1), ...diskState(), pushFailed(1), ...closed]);
      expect([trailing, await saved]).toEqual([trailing, "record-failed"]);
      expect([trailing, t.pump.reading().exchangeRefused, seqs(t)]).toEqual([trailing, 413, [1]]);
    }
  });

  it("lifts a refused push once a reset at equal text that lost its record retires the run, and carries the next edit at once", async () => {
    const t = await refusedSave();
    reply(t.net.sync, [hello(), snapshot("ab", 0, "lost", "unknown", {}, L2)]);
    await settle();
    expect([text(t), seqs(t), t.pump.reading().exchangeRefused]).toEqual(["ab", [], null]);
    type(t, "c");
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([2]);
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

  for (const status of [404, 401]) {
    it(`by a newer attempt takes nothing from a late ${status}`, async () => {
      const t = overSync();
      const late = t.net.sync;
      t.pump.wake({ gapMs: 4000, suspended: false });
      late.resolve({ status, body: null });
      await settle();
      expect([t.host.r.stopped, t.pump.reading().exchangeRefused]).toEqual([null, null]);
      t.net.socket.deliver(hello(), resume(1));
      expect(t.net.socket.pushes()).toHaveLength(1);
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

/// `b` typed, no socket ever opening, and a first exchange whose complete answer at head (a peer moved it to version 2) proves the attachment: the exchange carrying the edit starts at once, with the socket's retry armed behind it.
async function provenOverSync(): Promise<{ t: Rig; carrying: SyncCall }> {
  const t = overSync();
  expect(t.net.sync.body.push).toBeUndefined();
  reply(t.net.sync, [hello(), resume(1, L1, [peerEntry(1, { from: 0, insert: "P" })]), ...diskState()]);
  await settle();
  expect(t.host.r.base).toEqual({ epoch: L1, version: 2 });
  expect(t.net.syncs).toHaveLength(2);
  return { t, carrying: t.net.sync };
}

/// Runs the clock until the pump dials a socket, which fails before its hello, so the next exchange starts.
function socketFailsThenExchange(t: Rig): SyncCall {
  const [sockets, syncs] = [t.net.sockets.length, t.net.syncs.length];
  for (let ms = 0; ms < 10_000 && t.net.sockets.length === sockets; ms += 1) t.clock.advance(1);
  expect(t.net.sockets).toHaveLength(sockets + 1);
  t.net.socket.drop();
  expect(t.net.syncs).toHaveLength(syncs + 1);
  return t.net.sync;
}

describe("progress without a socket", () => {
  it("lands an edit through the next exchange at once, carrying the prefix from the proven attachment at its base", async () => {
    const { t, carrying } = await provenOverSync();
    const push = carrying.body.push!;
    expect(push.updates.map((u) => u.seq)).toEqual([1]);
    expect([carrying.body.epoch, carrying.body.version, push.epoch, push.version]).toEqual([L1, 2, L1, 2]);
    expect(carrying.body.base_sha256).toBe(sha256Hex("Pa"));
    expect(t.pump.reading().status).toBe("unsaved");
    reply(carrying, [hello(), resume(2), ...diskState(), echo(push), pushOk(3)]);
    await settle();
    expect([seqs(t), text(t), t.pump.reading().status]).toEqual([[], "Pab", "saved"]);
    expect(t.net.syncs).toHaveLength(2);
  });

  it("carries each later edit by an exchange at once while the sync route answers, reading unsaved however long it takes", async () => {
    const { t, carrying } = await provenOverSync();
    reply(carrying, [hello(), resume(2), ...diskState(), echo(carrying.body.push!), pushOk(3)]);
    await settle();
    type(t, "c");
    expect(t.net.syncs).toHaveLength(3);
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([2]);
    t.clock.advance(5000);
    expect(t.pump.reading().status).toBe("unsaved");
  });

  it("keeps the socket's retry in the background: due during an exchange, it dials as the exchange ends", async () => {
    const { t, carrying } = await provenOverSync();
    t.clock.advance(1000);
    expect(t.net.sockets).toHaveLength(1);
    reply(carrying, [hello(), resume(2), ...diskState(), echo(carrying.body.push!), pushOk(3)]);
    await settle();
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.socket.query).toMatchObject({ client: "c1", version: 3 });
  });

  const DOUBTFUL: [string, (t: Rig, c: SyncCall) => void][] = [
    ["a 503", (_t, c) => c.resolve({ status: 503, body: null })],
    ["the timeout", (t) => t.clock.advance(8000)],
    ["a network failure", (_t, c) => c.reject(new TypeError("network"))],
    ["a reply that leaves its push unanswered", (_t, c) => reply(c, [hello(), resume(2), ...diskState()])],
  ];
  for (const [name, lose] of DOUBTFUL) {
    it(`attaches only, at the socket's pace, after ${name} on a carrying exchange`, async () => {
      const { t, carrying } = await provenOverSync();
      expect(carrying.body.push).toBeDefined();
      lose(t, carrying);
      await settle();
      expect(t.host.r.attachedClient).toBeNull();
      expect(t.pump.reading().status).toBe("offline");
      expect(t.net.syncs).toHaveLength(2);
      const next = socketFailsThenExchange(t);
      expect(next.body.push).toBeUndefined();
      expect(t.host.r.held.get("c1")?.sentUpTo).toBe(1);
    });
  }

  it("proves nothing by a resume whose own disk state never came: the next request attaches only, at the socket's pace", async () => {
    const t = overSync();
    reply(t.net.sync, [hello(), resume(1)]);
    await settle();
    expect([t.host.r.attachedClient, t.pump.reading().status, t.net.syncs.length]).toEqual([null, "offline", 1]);
    expect(socketFailsThenExchange(t).body.push).toBeUndefined();
  });

  it("proves nothing by a push answered ahead of the resume's own disk state", async () => {
    const { t, carrying } = await provenOverSync();
    reply(carrying, [hello(), resume(2), echo(carrying.body.push!), pushOk(3), ...diskState()]);
    await settle();
    // The echo already read settles the edit; the attachment is not proved.
    expect([seqs(t), text(t), t.host.r.attachedClient]).toEqual([[], "Pab", null]);
    type(t, "c");
    expect(t.net.syncs).toHaveLength(2);
    expect(socketFailsThenExchange(t).body.push).toBeUndefined();
  });

  it("carries again only after the push retry backoff when an answer is stale at the head the last stale named, and at once after a catch-up", async () => {
    const { t, carrying } = await provenOverSync();
    reply(carrying, [hello(), resume(2), ...diskState(), pushStale(2)]);
    await settle();
    expect(t.net.syncs).toHaveLength(3);
    for (const delay of [250, 500]) {
      const n = t.net.syncs.length;
      reply(t.net.sync, [hello(), resume(2), ...diskState(), pushStale(2)]);
      await settle();
      t.clock.advance(delay - 1);
      await settle();
      expect([delay, t.net.syncs.length]).toEqual([delay, n]);
      t.clock.advance(1);
      await settle();
      expect(t.net.syncs).toHaveLength(n + 1);
      expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
    }
    const n = t.net.syncs.length;
    reply(t.net.sync, [hello(), resume(2, L1, [peerEntry(2, { from: 0, insert: "Q" })]), ...diskState(), pushStale(3)]);
    await settle();
    expect(t.net.syncs).toHaveLength(n + 1);
    expect(t.net.sync.body.push).toMatchObject({ version: 3, updates: [{ seq: 1 }] });
  });

  it("carries again only after the push retry backoff when answers are stale at or below a head a stale already named, however they alternate", async () => {
    const { t, carrying } = await provenOverSync();
    reply(carrying, [hello(), resume(2), ...diskState(), pushStale(2)]);
    await settle();
    expect(t.net.syncs).toHaveLength(3);
    for (const [stale, delay] of [[1, 250], [2, 500]]) {
      const n = t.net.syncs.length;
      reply(t.net.sync, [hello(), resume(2), ...diskState(), pushStale(stale)]);
      await settle();
      t.clock.advance(delay - 1);
      await settle();
      expect([stale, t.net.syncs.length]).toEqual([stale, n]);
      t.clock.advance(1);
      await settle();
      expect([stale, t.net.syncs.length]).toEqual([stale, n + 1]);
    }
    expect([t.host.r.base?.version, t.net.sync.body.push?.version]).toEqual([2, 2]);
  });

  it("asks for a snapshot by an exchange at once when a reset is owed with nothing queued", async () => {
    const t = rig();
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.net.syncs).toHaveLength(1);
    t.host.r = { ...t.host.r, pendingReset: true };
    t.pump.kick();
    expect(t.net.syncs).toHaveLength(2);
    expect(t.net.sync.body).toMatchObject({ snapshot: 1 });
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("attaches only after a reply cut short by a frame, even with its push answered", async () => {
    const { t, carrying } = await provenOverSync();
    type(t, "c");
    reply(carrying, [hello(), resume(2), ...diskState(), echo(carrying.body.push!), pushOk(3), { type: "closed", reason: "idle" }]);
    await settle();
    expect(seqs(t)).toEqual([2]);
    expect(t.net.syncs).toHaveLength(2);
    expect(socketFailsThenExchange(t).body.push).toBeUndefined();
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

  it("drops the proof at a socket's hello: the next exchange attaches only", async () => {
    const { t, carrying } = await provenOverSync();
    reply(carrying, [hello(), resume(2), ...diskState(), echo(carrying.body.push!), pushOk(3)]);
    await settle();
    t.clock.advance(1000);
    expect(t.host.r.attachedClient).toBe("c1");
    t.net.socket.deliver(hello());
    expect(t.host.r.attachedClient).toBeNull();
    t.net.socket.drop();
    type(t, "c");
    expect(t.net.syncs).toHaveLength(3);
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("hands over to a returning socket, which pushes what is left once", async () => {
    const { t, carrying } = await provenOverSync();
    t.clock.advance(1000);
    reply(carrying, [hello(), resume(2), ...diskState(), echo(carrying.body.push!), pushOk(3)]);
    await settle();
    const s = t.net.socket;
    type(t, "c");
    expect(t.net.syncs).toHaveLength(2);
    s.deliver(hello(), resume(3));
    expect(s.lastPush()).toMatchObject({ version: 3, updates: [{ seq: 2 }] });
    land(s);
    expect([sentPushes(t), t.net.syncs.filter((c) => c.body.push !== undefined).length]).toEqual([1, 1]);
    expect(t.pump.reading().status).toBe("saved");
  });

  it("pushes nothing again over a returning socket that an exchange already landed", async () => {
    const { t, carrying } = await provenOverSync();
    reply(carrying, [hello(), resume(2), ...diskState(), echo(carrying.body.push!), pushOk(3), flushFrame(false)]);
    await settle();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), resume(3));
    expect(sentPushes(t)).toBe(0);
    expect(t.pump.reading().status).toBe("saved");
  });
});

/// S `a` under a 4-byte budget: an update that takes the text past it and a later one that brings T back to `ab`, queued before any socket answers. The first socket fails before its hello and the sync route's first exchange answers whole.
async function overThenBackOverSync(setup: (t: Rig) => void = () => {}): Promise<Rig> {
  const t = rig();
  t.host.maxEditableBytes = 4;
  setup(t);
  t.pump.start();
  type(t, "xxxxxx");
  edit(t, { from: 1, to: 7, insert: "b" });
  expect([text(t), seqs(t)]).toEqual(["ab", [1, 2]]);
  t.net.socket.drop();
  reply(t.net.sync, [hello(), resume(1), ...diskState()]);
  await settle();
  return t;
}

describe("the size rules without a socket", () => {
  it("replaces an unsent run over the budget once its record and T are stored, and carries the built update", async () => {
    const t = await overThenBackOverSync();
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    expect(t.host.stores).toBe(1);
    expect(seqs(t)).toEqual([3]);
    expect(t.net.syncs).toHaveLength(2);
    const push = t.net.sync.body.push!;
    expect(push.updates.map((u) => u.seq)).toEqual([3]);
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(push), pushOk(2)]);
    await settle();
    expect([seqs(t), text(t), t.pump.reading().status, t.pump.reading().sizeBlocked]).toEqual([[], "ab", "saved", null]);
  });

  it("names the block while the spent record is unproved, carrying nothing", async () => {
    const t = await overThenBackOverSync((r) => {
      r.host.spentOk = false;
    });
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    expect(t.pump.reading().sizeBlocked).toBe("unproved-spent");
    expect(seqs(t)).toEqual([1, 2]);
    expect(t.net.syncs).toHaveLength(1);
    expect(t.host.r.held.get("c1")?.sentUpTo).toBe(0);
  });

  it("names T over the budget as a size block", async () => {
    const t = rig();
    t.host.maxEditableBytes = 4;
    t.pump.start();
    type(t, "xxxxxx");
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.pump.reading().sizeBlocked).toBe("over-budget");
    expect(t.net.syncs).toHaveLength(1);
  });

  it("never carries numbers whose spent record is proved, after a failed store and a rebase that brings the run under the budget", async () => {
    const t = rig();
    t.host.maxEditableBytes = 3;
    t.host.storeOk = false;
    t.pump.start();
    type(t, "bbb");
    edit(t, { from: 3, to: 4 });
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.pump.reading().sizeBlocked).toBe("unproved-store");
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    // A Save's answer brings a peer's deletion, after which every text of the run fits.
    const saved = t.pump.save();
    expect(t.net.sync.body.push).toBeUndefined();
    reply(t.net.sync, [hello(), resume(1, L1, [peerEntry(1, { from: 0, to: 1 })]), { type: "conflict", active: false }, flushFrame(false), flushFrame(false)]);
    await settle();
    expect(await saved).toBe("blocked");
    expect(text(t)).toBe("bb");
    t.net.socket.drop();
    expect(t.net.sync.body.push).toBeUndefined();
    expect(t.net.syncs.every((c) => c.body.push === undefined)).toBe(true);
  });

  it("distrusts a sent run over the budget once its record is proved, and attaches for a snapshot", async () => {
    const t = rig();
    t.pump.start();
    type(t, "xxxxxx");
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    // The carrying exchange's push is left unanswered: sent, in doubt.
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    edit(t, { from: 1, to: 7, insert: "b" });
    t.host.maxEditableBytes = 4;
    socketFailsThenExchange(t);
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    expect(t.host.r.distrusted.has("c1")).toBe(true);
    expect(t.net.sync.body).toMatchObject({ snapshot: 1 });
    expect(t.net.sync.body.push).toBeUndefined();
  });
});
