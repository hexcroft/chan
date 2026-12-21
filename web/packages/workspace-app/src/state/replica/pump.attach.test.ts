import { describe, expect, it } from "vitest";
import {
  errorFrame,
  hello,
  holdsStop,
  L1,
  land,
  live,
  reply,
  resume,
  rig,
  settle,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import { sha256Hex } from "./sha256";

/// Starts with one edit queued and lets the first socket fail before its
/// hello, so the sync route takes the attach.
function overSync(): Rig {
  const t = rig();
  t.pump.start();
  type(t, "b");
  t.net.socket.drop();
  expect(t.net.syncs).toHaveLength(1);
  return t;
}

const LACKING: [string, unknown][] = [
  ["no caps", { type: "hello" }],
  ["durable-ack alone", hello(["durable-ack"])],
  ["lineage alone", hello(["lineage"])],
  ["caps that are not a list", hello("durable-ack,lineage")],
];

describe("attach", () => {
  it("sends nothing before start, then attaches under the head run's client with the base and S's hash", () => {
    const t = rig();
    type(t, "b");
    t.clock.advance(10_000);
    expect(t.net.sockets).toHaveLength(0);
    t.pump.start();
    expect(t.net.sockets).toHaveLength(1);
    expect(t.net.socket.query).toEqual({ client: "c1", epoch: L1, version: 1, base_sha256: sha256Hex("a") });
  });

  it("goes live only on a hello holding both caps and an answer, and pushes then", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const s = t.net.socket;
    s.deliver(hello(["lineage", "x", "durable-ack"]));
    expect(s.pushes()).toHaveLength(0);
    s.deliver(resume(1));
    expect(s.lastPush()).toMatchObject({ version: 1, epoch: L1, updates: [{ clientID: "c1", seq: 1 }] });
    expect(t.host.r.lineageServer).toBe(true);
  });

  it("drops an attempt whose first frame is not a hello, without stopping, and attaches again in backoff", () => {
    const t = rig();
    t.pump.start();
    const s = t.net.socket;
    s.deliver(resume(1));
    expect(s.closed).toBe(true);
    expect(t.host.r.stopped).toBeNull();
    t.clock.advance(999);
    expect(t.net.sockets).toHaveLength(1);
    t.clock.advance(1);
    expect(t.net.sockets).toHaveLength(2);
  });

  for (const [name, lacking] of LACKING) {
    it(`stops as older-server on a socket hello with ${name}, keeping T`, () => {
      const t = rig();
      t.pump.start();
      type(t, "b");
      t.net.socket.deliver(lacking, resume(1));
      holdsStop(t, "older-server", "ab");
    });

    it(`stops as older-server on a sync hello with ${name}, keeping T`, async () => {
      const t = overSync();
      reply(t.net.sync, [lacking, resume(1)]);
      await settle();
      holdsStop(t, "older-server", "ab");
    });
  }

  it("checks a reconnect's hello again after a connection that proved both caps", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    land(s);
    type(t, "c");
    s.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(["durable-ack"]), resume(2));
    holdsStop(t, "older-server", "abc");
  });

  it("checks every hello: a later one with a cap missing stops the load after one that proved both", () => {
    for (const later of [hello(["lineage"]), hello(["durable-ack"]), { type: "hello" }]) {
      const t = rig();
      const s = live(t);
      type(t, "b");
      s.deliver(later);
      holdsStop(t, "older-server", "ab");
    }
  });

  it("drops a later hello that holds both caps as out of place, without stopping", () => {
    const t = rig();
    const s = live(t);
    s.deliver(hello());
    expect(s.closed).toBe(true);
    expect(t.host.r.stopped).toBeNull();
  });

  it("checks a socket reconnect's hello with lineage alone after a socket that proved both caps", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    land(s);
    type(t, "c");
    s.drop();
    t.clock.advance(1000);
    const again = t.net.socket;
    again.deliver(hello(["lineage"]), resume(2));
    expect(again.pushes()).toHaveLength(0);
    holdsStop(t, "older-server", "abc");
  });

  it("drops a socket whose hello comes after the replica stopped naming the identity it opened with, and dials again at once", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const s1 = t.net.socket;
    expect(s1.query.snapshot).toBeUndefined();
    // A step from elsewhere asks for a snapshot while the socket dials.
    t.host.r = { ...t.host.r, pendingReset: true };
    s1.deliver(hello());
    expect(s1.closed).toBe(true);
    expect(t.host.r.attachingClient).toBeNull();
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.socket.query).toMatchObject({ client: "c1", version: 1, snapshot: 1 });
  });

  it("checks a sync hello after a socket that proved both caps", async () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    land(s);
    s.drop();
    t.clock.advance(1000);
    type(t, "c");
    t.net.socket.drop();
    reply(t.net.sync, [hello(["lineage"]), resume(2)]);
    await settle();
    holdsStop(t, "older-server", "abc");
  });

  it("stops as older-server on the sync route's 404", async () => {
    const t = overSync();
    t.net.sync.resolve({ status: 404, body: null });
    await settle();
    holdsStop(t, "older-server", "ab");
  });

  it("attaches again on every reconnect, at the reconnect's hello", () => {
    const t = rig();
    const s1 = live(t);
    s1.drop();
    expect(t.host.r.attachedClient).toBeNull();
    t.clock.advance(1000);
    const s2 = t.net.socket;
    expect(s2).not.toBe(s1);
    expect(t.host.r.attachingClient).toBeNull();
    s2.deliver(hello());
    expect(t.host.r.attachingClient).toBe("c1");
    s2.deliver(resume(1));
    expect(t.host.r.attachedClient).toBe("c1");
  });

  it("stops on a CR from a peer as the engine does, storing T", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver({ type: "updates", version: 1, epoch: L1, updates: [{ clientID: "p", changes: [1, [0, "x\r"]] }] });
    holdsStop(t, "crlf", "ab");
  });

  it("drops an attach answer the engine ignores, a resume while a reset is owed, and attaches again in backoff", () => {
    const t = rig();
    const s1 = live(t);
    s1.deliver(errorFrame("malformed-frame"));
    expect(t.host.r.pendingReset).toBe(true);
    t.clock.advance(1000);
    const s2 = t.net.socket;
    expect(s2.query.snapshot).toBe(1);
    s2.deliver(hello(), resume(1));
    expect([s2.closed, t.net.sockets.length, t.pump.reading().status]).toEqual([true, 2, "offline"]);
    t.clock.advance(1999);
    expect(t.net.sockets).toHaveLength(2);
    t.clock.advance(1);
    expect(t.net.socket.query.snapshot).toBe(1);
  });

  it("drops an error that comes before the hello without acting on its reason", () => {
    const t = rig();
    t.pump.start();
    t.net.socket.deliver(errorFrame("version-overflow"));
    expect(t.host.r.stopped).toBeNull();
    expect(t.net.socket.closed).toBe(true);
  });
});
