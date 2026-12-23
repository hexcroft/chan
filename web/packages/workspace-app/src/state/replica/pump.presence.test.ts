// The other attachments' carets as a pump's live socket relays them, and this page's own caret going out. The host hears the carets a socket's snapshot answer names, each caret that moves or goes after the answer, and their end when that socket's attempt ends, however it ends; a sync exchange's reply passes none on. A caret goes out only over a socket the server answered, while the pump may send, its binding stands and the replica holds nothing back from publication, with offsets the server can parse. Presence is never more than that: a caret heard confirms no edit and moves no reading, and a caret sent runs no turn, so no edit is pushed or marked sent by it and the silence clock runs on as it was.

import { ChangeSet } from "@codemirror/state";
import { describe, expect, it } from "vitest";
import {
  diskState,
  echo,
  hello,
  live,
  reply,
  resume,
  rig,
  settle,
  snapshot,
  type,
  type FakeSocket,
  type Rig,
} from "../../__tests__/replicaPump";
import type { Presence, ReplicaPump } from "./pump";
import { applyLocalTransaction, queueOf, replicaDoc, requestSnapshot } from "./replica";

const PEER = { id: 7, w: "peer-window", anchor: 1, head: 3, version: 1 };

/// A pump whose host records every word of presence it hears.
function heard(): { t: Rig; seen: Presence[] } {
  const t = rig();
  const seen: Presence[] = [];
  Object.assign(t.host, { presence: (p: Presence) => seen.push(p) });
  return { t, seen };
}

/// The pump's `sendCursor`, called where the pump has one.
function sendCursor(t: Rig, anchor: number, head: number): boolean | undefined {
  return (t.pump as Partial<Pick<ReplicaPump, "sendCursor">>).sendCursor?.(anchor, head);
}

function cursorsSent(s: FakeSocket): unknown[] {
  return s.sent.filter((f) => (f as { type?: unknown }).type === "cursor");
}

describe("the carets a live socket relays", () => {
  it("reach the host as each moves and goes, with the caret's own fields alone", () => {
    const { t, seen } = heard();
    const s = live(t);
    s.deliver({ type: "cursor", ...PEER, extra: "not a caret's" }, { type: "cursor-gone", id: 7 });

    expect(seen).toStrictEqual([{ kind: "moved", cursor: PEER }, { kind: "gone", id: 7 }]);
  });

  it("are seeded from the carets a socket's snapshot answer names", () => {
    const { t, seen } = heard();
    t.pump.start();
    t.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0, { cursors: [PEER] }));

    expect(seen).toStrictEqual([{ kind: "seed", cursors: [PEER] }]);
  });

  it.each([
    ["a socket that closes", (_t: Rig, s: FakeSocket) => s.drop()],
    ["a quiet socket the silence clock retires", (t: Rig) => {
      type(t, "b");
      t.clock.advance(4000);
    }],
    ["a freeze", (t: Rig) => t.pump.freeze()],
    ["a retirement", (t: Rig) => t.pump.retire()],
    ["a stop the server says", (_t: Rig, s: FakeSocket) => s.deliver({ type: "moved" })],
    ["a frame heard behind the host's barrier", (t: Rig, s: FakeSocket) => {
      t.host.barrier = true;
      s.deliver({ type: "cursor", ...PEER });
    }],
  ])("end at %s", (_name, end) => {
    const { t, seen } = heard();
    const s = live(t);
    s.deliver({ type: "cursor", ...PEER });
    end(t, s);

    expect({ closed: s.closed, last: seen.at(-1) }).toStrictEqual({ closed: true, last: { kind: "clear" } });
  });

  it("never come from a sync exchange's reply, whose end no frame would tell", async () => {
    const { t, seen } = heard();
    t.pump.start();
    // A socket that closes before its hello hands the attach to the sync route at once.
    t.net.socket.drop();
    reply(t.net.sync, [hello(), snapshot("a", 1, "gap", 0, { cursors: [PEER] }), { type: "cursor", ...PEER, id: 8 }, { type: "cursor-gone", id: 7 }]);
    await settle();

    expect({ answered: t.pump.reading().status, carets: seen.filter((p) => p.kind !== "clear") }).toStrictEqual({ answered: "saved", carets: [] });
  });

  it("confirm no edit and move no reading", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    const push = s.lastPush();
    const before = { reading: t.pump.reading(), changes: t.host.changes };
    s.deliver({ type: "cursor", ...PEER, version: push.version + push.updates.length }, { type: "cursor-gone", id: 7 });
    const after = { queued: queueOf(t.host.r).length, settled: t.pump.settledNow(), reading: t.pump.reading(), changes: t.host.changes };
    s.deliver(echo(push));

    expect({ after, settled: t.pump.settledNow() }).toStrictEqual({
      after: { queued: 1, settled: false, reading: before.reading, changes: before.changes },
      settled: true,
    });
  });

  it("are no attach answer when one comes first: the socket ends and the edit waiting for an answer is not pushed", () => {
    const t = rig();
    type(t, "b");
    t.pump.start();
    const s = t.net.socket;
    s.deliver(hello(), { type: "cursor", ...PEER });

    expect({ closed: s.closed, pushes: s.pushes().length }).toStrictEqual({ closed: true, pushes: 0 });
  });
});

describe("this page's caret", () => {
  it("goes out as one cursor frame over a socket the server answered", () => {
    const t = rig();
    const s = live(t);
    const sent = sendCursor(t, 2, 5);

    expect({ sent, frames: cursorsSent(s) }).toStrictEqual({ sent: true, frames: [{ type: "cursor", anchor: 2, head: 5 }] });
  });

  it("leaves the silence clock as it was", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    t.clock.advance(3000);
    sendCursor(t, 1, 1);
    t.clock.advance(999);
    const open = !s.closed;
    t.clock.advance(1);

    expect({ frames: cursorsSent(s).length, open, closed: s.closed }).toStrictEqual({ frames: 1, open: true, closed: true });
  });

  it("runs no turn of the pump: an edit it has not been told of stays unsent, and nothing it reads moves", () => {
    const t = rig();
    const s = live(t);
    t.host.apply(applyLocalTransaction(t.host.r, ChangeSet.of({ from: 1, insert: "b" }, replicaDoc(t.host.r).length)));
    const before = { held: structuredClone([...t.host.r.held]), changes: t.host.changes };
    sendCursor(t, 2, 2);
    const after = { frames: cursorsSent(s).length, pushes: s.pushes().length, held: [...t.host.r.held], changes: t.host.changes };
    t.pump.kick();

    expect({ after, pushedOnKick: s.pushes().length }).toStrictEqual({
      after: { frames: 1, pushes: 0, held: before.held, changes: before.changes },
      pushedOnKick: 1,
    });
  });

  it("is taken back, with no throw and no redial, over a socket that can no longer send", () => {
    const t = rig();
    const s = live(t);
    // The socket ended before its close was heard: a send on it throws.
    s.closed = true;
    let sent: boolean | undefined;
    expect(() => {
      sent = sendCursor(t, 1, 1);
    }).not.toThrow();

    expect({ sent, sockets: t.net.sockets.length }).toStrictEqual({ sent: false, sockets: 1 });
  });

  it("does not go over a socket the server has not answered", () => {
    const t = rig();
    t.pump.start();
    const s = t.net.socket;
    s.deliver(hello());

    expect({ sent: sendCursor(t, 1, 1) ?? false, frames: cursorsSent(s) }).toStrictEqual({ sent: false, frames: [] });
  });

  it("does not go while the host's barrier is raised, before the pump is frozen", () => {
    const t = rig();
    const s = live(t);
    t.host.barrier = true;

    expect({ sent: sendCursor(t, 1, 1) ?? false, frames: cursorsSent(s), open: !s.closed }).toStrictEqual({ sent: false, frames: [], open: true });
  });

  it("does not go once the binding no longer stands", () => {
    const t = rig();
    const s = live(t);
    t.host.bound = false;

    expect({ sent: sendCursor(t, 1, 1) ?? false, frames: cursorsSent(s) }).toStrictEqual({ sent: false, frames: [] });
  });

  it("does not go while the replica holds its text back from publication", () => {
    const t = rig();
    const s = live(t);
    t.host.apply(requestSnapshot(t.host.r));

    expect({ sent: sendCursor(t, 1, 1) ?? false, frames: cursorsSent(s) }).toStrictEqual({ sent: false, frames: [] });
  });

  it.each([
    ["an anchor", -1, 1],
    ["an anchor", 1.5, 1],
    ["a head", 1, -1],
    ["a head", 1, Number.NaN],
  ])("does not go with %s that is not a whole number from 0 (%s, %s)", (_what, anchor, head) => {
    const t = rig();
    const s = live(t);

    expect({ sent: sendCursor(t, anchor, head) ?? false, frames: cursorsSent(s), open: !s.closed }).toStrictEqual({ sent: false, frames: [], open: true });
  });

  it("does not go with no socket up, the sync route leading", async () => {
    const t = rig();
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();

    expect({ sent: sendCursor(t, 1, 1) ?? false, sockets: t.net.sockets.map((s) => cursorsSent(s).length) }).toStrictEqual({ sent: false, sockets: [0] });
  });
});
