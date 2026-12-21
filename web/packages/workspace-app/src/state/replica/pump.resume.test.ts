// A push whose answers were lost with its socket is settled by what the
// reconnect's resume says the server holds: its echo there settles it with
// nothing sent again, a resume at the head an echo already reached sends
// nothing, and a resume without it sends the same numbers once. A frame
// whose own echo, after a peer's entry that fits, is not the queue's head
// commits nothing of the frame, the peer's entry included, and the pump
// attaches again at once for a snapshot.

import { ChangeSet } from "@codemirror/state";
import { describe, expect, it } from "vitest";
import {
  answer,
  echo,
  hello,
  L1,
  land,
  live,
  peerEntry,
  resume,
  rig,
  seqs,
  text,
  type,
  type FakeSocket,
  type Rig,
} from "../../__tests__/replicaPump";
import type { PushFrame, UpdateJson } from "./wire";

/// A live pump over `a` with `b` typed and pushed at version 1, its socket
/// then lost with no answer heard, and the socket the backoff dials next.
function lostWithItsSocket(heard: (s: FakeSocket, p: PushFrame) => void = () => {}): { t: Rig; p: PushFrame; s: FakeSocket } {
  const t = rig();
  const first = live(t);
  type(t, "b");
  const p = first.lastPush();
  heard(first, p);
  first.drop();
  t.clock.advance(1000);
  const s = t.net.socket;
  expect(s).not.toBe(first);
  return { t, p, s };
}

/// The person's `b` as the server logs it after the peer's `P` at the start.
function ownAfterPeer(over: Partial<UpdateJson> = {}): UpdateJson {
  return { clientID: "c1", seq: 1, changes: ChangeSet.of({ from: 2, insert: "b" }, 2).toJSON(), ...over };
}

describe("a push whose answers went with its socket", () => {
  it("settles by its echo in the reconnect's resume, under the same client and position, sending nothing again", () => {
    const { t, p, s } = lostWithItsSocket();
    s.deliver(hello(), resume(1, L1, p.updates));

    expect({
      query: { client: s.query.client, version: s.query.version, snapshot: s.query.snapshot },
      queue: seqs(t),
      pushes: s.pushes().length,
      text: text(t),
      nextSeq: t.host.r.nextSeq,
      status: t.pump.reading().status,
    }).toEqual({
      query: { client: "c1", version: 1, snapshot: undefined },
      queue: [],
      pushes: 0,
      text: "ab",
      nextSeq: 2,
      status: "saved",
    });
  });

  it("settles by its echo after a peer's entry in the resume, mapped over it", () => {
    const { t, s } = lostWithItsSocket();
    s.deliver(hello(), resume(1, L1, [peerEntry(1, { from: 0, insert: "P" }), ownAfterPeer()]));

    expect({ queue: seqs(t), pushes: s.pushes().length, text: text(t), synced: t.host.r.synced?.toString(), status: t.pump.reading().status })
      .toEqual({ queue: [], pushes: 0, text: "Pab", synced: "Pab", status: "saved" });
  });

  it("sends nothing again when its echo came and only its ok was lost: the reconnect attaches at the head the echo reached", () => {
    const { t, s } = lostWithItsSocket((first, p) => first.deliver(echo(p)));
    const query = s.query.version;
    s.deliver(hello(), resume(2, L1));

    expect({ query, queue: seqs(t), pushes: s.pushes().length, status: t.pump.reading().status })
      .toEqual({ query: 2, queue: [], pushes: 0, status: "saved" });
  });

  it("is sent once more under the same numbers when the server never recorded it, and lands once", () => {
    const { t, s } = lostWithItsSocket();
    answer(t, s);
    const again = s.pushes().map((p) => ({ version: p.version, updates: p.updates.map((u) => [u.clientID, u.seq]) }));
    land(s);

    expect({ again, nextSeq: t.host.r.nextSeq, queue: seqs(t), text: text(t), status: t.pump.reading().status }).toEqual({
      again: [{ version: 1, updates: [["c1", 1]] }],
      nextSeq: 2,
      queue: [],
      text: "ab",
      status: "saved",
    });
  });
});

describe("a live frame whose own echo after a fitting peer entry", () => {
  const cases = [
    ["is the queue's head commits both", ownAfterPeer(), {
      text: "Pab", synced: "Pab", queue: [], closed: false, sockets: 1, snapshot: undefined, reset: false,
    }],
    ["carries another seq commits nothing and attaches again at once for a snapshot", ownAfterPeer({ seq: 2 }), {
      text: "ab", synced: "a", queue: [1], closed: true, sockets: 2, snapshot: 1, reset: true,
    }],
    ["carries other changes commits nothing and attaches again at once for a snapshot", ownAfterPeer({
      changes: ChangeSet.of({ from: 2, insert: "Z" }, 2).toJSON(),
    }), {
      text: "ab", synced: "a", queue: [1], closed: true, sockets: 2, snapshot: 1, reset: true,
    }],
  ] as const;

  it.each(cases)("%s", (_name, own, expected) => {
    const t = rig();
    const s = live(t);
    type(t, "b");

    s.deliver({ type: "updates", version: 1, epoch: L1, updates: [peerEntry(1, { from: 0, insert: "P" }), own] });

    expect({
      text: text(t),
      synced: t.host.r.synced?.toString(),
      queue: seqs(t),
      closed: s.closed,
      sockets: t.net.sockets.length,
      snapshot: t.net.socket.query.snapshot,
      reset: t.host.r.pendingReset,
    }).toEqual(expected);
  });
});
