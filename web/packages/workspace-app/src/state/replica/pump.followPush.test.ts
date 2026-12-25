// A follow that starts while no attempt is registered, on the sync route between exchanges, ends nothing the server holds, so the attachment the last whole exchange proved still stands under the replica: a push could be built from it as an ordinary exchange builds one. The follow's lookup and probe go out attach-only all the same, and the edits queued at the old path wait for the commit, then go out once at the destination.

import { ChangeSet } from "@codemirror/state";
import { describe, expect, it } from "vitest";
import { createPump, type PumpSocket, type SyncBody } from "./pump";
import { applyLocalTransaction, queueOf, replicaDoc } from "./replica";
import { diskState, FakeClock, FakeHost, FakeNet, hello, L1, load, reply, resume, settle, type, type Rig } from "../../__tests__/replicaPump";

const A = "docs/a.md";
const B = "docs/b.md";
const X = "7c".repeat(16);

function moved(from: string, to: string, done: boolean): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: X, done };
}

/// A network whose sockets never open: every attach goes over the sync route.
class SyncOnlyNet extends FakeNet {
  override openSocket(): PumpSocket {
    throw new Error("no sockets here");
  }
}

/// A pump at `A`, on sockets or, with `sync`, on the sync route alone.
function at(sync: boolean): Rig {
  const host = new FakeHost(load("a"));
  host.at = { path: A, renames: 0 };
  const net = sync ? new SyncOnlyNet() : new FakeNet();
  const clock = new FakeClock();
  return { host, net, clock, pump: createPump(host, net, clock) };
}

/// Types `text` as the app's hub installs an edit: the step goes in at once, and the pump hears of it only by the kick at the end of the turn.
function typeUnheard(t: Rig, text: string): void {
  const len = replicaDoc(t.host.r).length;
  t.host.apply(applyLocalTransaction(t.host.r, ChangeSet.of({ from: len, insert: text }, len)));
}

function queued(t: Rig): Array<[string, number]> {
  return queueOf(t.host.r).map((u): [string, number] => [u.client, u.seq]);
}

function attachment(t: Rig) {
  return { client: t.host.r.attachedClient, lineage: t.host.r.lineageServer };
}

/// The updates a request carried, as client and number, or null for an attach alone.
function carried(body: SyncBody): Array<[string, number]> | null {
  return body.push?.updates.map((u): [string, number] => [u.clientID, u.seq]) ?? null;
}

/// A follow's request at either path: the attach at the replica's base, and nothing else.
const ATTACH_ONLY = { path: "n.md", w: "w1", client: "c1", epoch: L1, version: 1, base_sha256: expect.any(String) };

describe("a follow that starts between exchanges on the sync route, while the last one's attachment stands", () => {
  it("started in the turn of an edit: the lookup and the probe carry nothing, and the edit goes out once at the destination", async () => {
    const t = at(true);
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    const proven = attachment(t);

    typeUnheard(t, "b");
    t.pump.moveHint("provisional");
    t.pump.kick();
    const lookup = { body: t.net.sync.body, attachment: attachment(t), queued: queued(t) };
    reply(t.net.sync, [hello(), moved(A, B, true)]);
    await settle();
    const probe = { body: t.net.sync.body, queued: queued(t) };
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();

    expect({ proven, lookup, probe, dials: t.net.dials, at: t.host.at, carried: t.net.syncs.map((c) => carried(c.body)) }).toEqual({
      proven: { client: "c1", lineage: true },
      lookup: { body: ATTACH_ONLY, attachment: { client: "c1", lineage: true }, queued: [["c1", 1]] },
      probe: { body: ATTACH_ONLY, queued: [["c1", 1]] },
      dials: [{ via: "sync", path: A }, { via: "sync", path: A }, { via: "sync", path: B }, { via: "sync", path: B }],
      at: { path: B, renames: 1 },
      carried: [null, null, null, [["c1", 1]]],
    });
  });

  it("with an edit typed while the lookup's socket has not opened: the exchange that takes the lookup over carries nothing, nor does the probe's, and the edit goes out once at the destination", async () => {
    const t = at(false);
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    const proven = attachment(t);

    t.pump.moveHint("provisional");
    type(t, "b");
    const unopened = { sent: [...t.net.socket.sent], posted: t.net.syncs.length };
    t.net.socket.drop();
    const lookup = { body: t.net.sync.body, attachment: attachment(t), queued: queued(t) };
    reply(t.net.sync, [hello(), moved(A, B, true)]);
    await settle();
    t.net.socket.drop();
    const probe = { body: t.net.sync.body, queued: queued(t) };
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();

    expect({ proven, unopened, lookup, probe, dials: t.net.dials, at: t.host.at, carried: t.net.syncs.map((c) => carried(c.body)) }).toEqual({
      proven: { client: "c1", lineage: true },
      unopened: { sent: [], posted: 1 },
      lookup: { body: ATTACH_ONLY, attachment: { client: "c1", lineage: true }, queued: [["c1", 1]] },
      probe: { body: ATTACH_ONLY, queued: [["c1", 1]] },
      dials: [
        { via: "ws", path: A }, { via: "sync", path: A },
        { via: "ws", path: A }, { via: "sync", path: A },
        { via: "ws", path: B }, { via: "sync", path: B },
        { via: "sync", path: B },
      ],
      at: { path: B, renames: 1 },
      carried: [null, null, null, [["c1", 1]]],
    });
  });
});
