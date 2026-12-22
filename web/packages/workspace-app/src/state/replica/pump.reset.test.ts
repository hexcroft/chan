import { describe, expect, it } from "vitest";
import { hello, live, rig, seqs, snapshot, text, type, type Rig } from "../../__tests__/replicaPump";

/// What the pump does from here on, in order: each store of the copy it asks the host for and each frame it sends on a socket.
function watch(t: Rig): string[] {
  const order: string[] = [];
  const store = t.host.storeNow.bind(t.host);
  t.host.storeNow = () => {
    order.push("store");
    return store();
  };
  const open = t.net.openSocket.bind(t.net);
  t.net.openSocket = (query) => {
    const s = open(query);
    const send = s.send.bind(s);
    s.send = (frame) => {
      order.push((JSON.parse(frame) as { type: string }).type);
      send(frame);
    };
    return s;
  };
  return order;
}

describe("a reset's settlement", () => {
  it("stores the copy at the new position before the push the kept queue leads to", () => {
    const t = rig();
    const order = watch(t);
    t.pump.start();
    type(t, "b");
    expect(order).toEqual([]);
    // The server moved on to version 5 with the same text and none of this page's numbers: the queue stays, on the new position.
    t.net.socket.deliver(hello(), snapshot("a", 5, "gap", 0));
    expect([seqs(t), t.host.r.base?.version]).toEqual([[1], 5]);
    expect(order).toEqual(["store", "push"]);
    expect(t.net.socket.lastPush()).toMatchObject({ version: 5, updates: [{ clientID: "c1", seq: 1 }] });
  });

  it("stores the copy of a reset that asks in the turn it asks", () => {
    const t = rig();
    const order = watch(t);
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), snapshot("z", 2, "gap", "unknown"));
    expect(t.host.r.question).not.toBeNull();
    expect([order, text(t)]).toEqual([["store"], "ab"]);
  });

  it("stores the copy of a reset that adopts the server's text", () => {
    const t = rig();
    const order = watch(t);
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), snapshot("ab", 2, "gap", 0));
    expect([seqs(t), t.host.r.question, order]).toEqual([[], null, ["store"]]);
  });

  it("stores the copy of a first answer that asks against the text the file must hold", () => {
    const t = rig();
    t.host.verifyText = "a";
    const order = watch(t);
    t.pump.start();
    t.net.socket.deliver(hello(), snapshot("other", 2, "first", 0));
    expect([t.host.r.question !== null, t.host.verifiedCalls, order]).toEqual([true, 1, ["store"]]);
  });

  it("stores nothing for an attach answered by a resume", () => {
    const t = rig();
    const order = watch(t);
    live(t);
    type(t, "b");
    expect(order).toEqual(["push"]);
  });
});
