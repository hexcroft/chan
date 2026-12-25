// A word that a pumped document's file may be gone (a `removed`, a refused attach) never marks it missing by itself: the pump checks. Each cycle of the check asks the files route with a GET of the address, then the document route attach-only; only the refusal of the fresh attach a current 404 entitles, under the same attempt, proves the file gone. Any other answer of the GET goes on with an attach in the attach backoff and never another GET first, and any other answer of the attach is read as a follow reads the old path, with the word of a move the check holds: a resume there ends the check, a redirect hands it to a follow, and a history that is not the document's after a word that it moved takes the stop that keeps the text. Every attach of the check has the attach-only deadline. While the page's own move takes the address away the check asks nothing. Nothing is pushed or flushed meanwhile.

import { describe, expect, it } from "vitest";
import { ATTACH_RETRY_MIN_MS, createPump, PROBE_TIMEOUT_MS, type PumpSocket } from "./pump";
import { loadReplica, replicaDoc } from "./replica";
import {
  diskState,
  errorFrame,
  FakeClock,
  FakeHost,
  FakeNet,
  hello,
  L1,
  L2,
  live,
  load,
  reply,
  resume,
  rig,
  settle,
  snapshot,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";

/// The address of every rig here (the builders' snapshots name it), and a destination.
const A = "n.md";
const B = "docs/b.md";
const X = "3c".repeat(16);

function moved(from: string, to: string, done: boolean): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: X, done };
}

/// A network whose sockets never open: every attach goes over the sync route.
class SyncOnlyNet extends FakeNet {
  override openSocket(): PumpSocket {
    throw new Error("no sockets here");
  }
}

function syncRig(): Rig {
  const host = new FakeHost(load("a"));
  const net = new SyncOnlyNet();
  const clock = new FakeClock();
  return { host, net, clock, pump: createPump(host, net, clock) };
}

function refuse(t: Rig): void {
  t.net.socket.deliver(hello(), errorFrame("attach-failed"));
}

async function probed(t: Rig, found: "present" | "absent" | "unknown" | Error): Promise<void> {
  const probe = t.host.probes[t.host.probes.length - 1];
  // An assertion, so a pump that asked the files route nothing fails as a test, not as a crash of its helper.
  if (probe === undefined) expect.fail("no file probe was asked");
  if (found instanceof Error) probe.reject(found);
  else probe.resolve(found);
  await settle();
}

/// What the pump says of the file.
function said(t: Rig) {
  const r = t.pump.reading();
  return { missing: r.missing, unchecked: r.unchecked, checking: r.checking, stop: r.stop };
}
const CHECKING = { missing: false, unchecked: true, checking: true, stop: null };
const MISSING = { missing: true, unchecked: false, checking: false, stop: null };

/// A started pump with "b" typed and queued whose socket heard `removed` after its answer.
function removedWhileTyping(): Rig {
  const t = rig();
  const s = live(t);
  type(t, "b");
  s.deliver({ type: "removed" });
  return t;
}

describe("an absence check over a socket", () => {
  it("starts on a removed frame with a GET of the address, storing the text at once, and only the refusal of the fresh attach its 404 entitles marks the file missing, the text kept", async () => {
    const t = removedWhileTyping();
    const first = t.net.sockets[0]!;
    const asked = { probes: t.host.probes.length, closed: first.closed, said: said(t), stores: t.host.stores };
    await probed(t, "absent");
    const afterGet = { said: said(t), dials: t.net.dials.slice(1), stores: t.host.stores };
    const fresh = t.net.socket;
    fresh.deliver(hello());
    const sentAfterHello = [...fresh.sent];
    fresh.deliver(errorFrame("attach-failed"));

    expect({ asked, afterGet, sentAfterHello, said: said(t), text: text(t), stores: t.host.stores }).toEqual({
      asked: { probes: 1, closed: true, said: CHECKING, stores: 1 },
      afterGet: { said: CHECKING, dials: [{ via: "ws", path: A }], stores: 1 },
      sentAfterHello: [],
      said: MISSING,
      text: "ab",
      stores: 2,
    });
  });

  it("voids a 404 when the attempt changes before the fresh attach is refused: a wake's attach, or the one dialed again after the deadline, proves nothing, and the next cycle asks again", async () => {
    const t = rig();
    t.pump.start();
    refuse(t);
    await probed(t, "absent");
    t.pump.wake({ gapMs: 4000, suspended: false });
    refuse(t);
    const afterWake = { said: said(t), probes: t.host.probes.length, sockets: t.net.sockets.length };
    await probed(t, "absent");
    const fresh = t.net.socket;
    t.clock.advance(8000);
    const timedOut = fresh.closed;
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    refuse(t);
    const afterDeadline = { said: said(t), probes: t.host.probes.length };
    await probed(t, "absent");
    refuse(t);

    expect({ afterWake, timedOut, afterDeadline, said: said(t) }).toEqual({
      afterWake: { said: CHECKING, probes: 2, sockets: 3 },
      timedOut: true,
      afterDeadline: { said: CHECKING, probes: 3 },
      said: MISSING,
    });
  });

  it("proves nothing from a refusal earlier than its GET or beside it: a wake while the GET is out goes on attach-only, and that GET's late 404 counts for nothing", async () => {
    const t = rig();
    t.pump.start();
    refuse(t);
    const first = t.host.probes[0]!;
    t.pump.wake({ gapMs: 4000, suspended: false });
    const woke = { aborted: first.signal.aborted, sockets: t.net.sockets.length, probes: t.host.probes.length };
    first.resolve("absent");
    await settle();
    const late = { said: said(t), sockets: t.net.sockets.length };
    refuse(t);

    expect({ woke, late, said: said(t), probes: t.host.probes.length }).toEqual({
      woke: { aborted: true, sockets: 2, probes: 1 },
      late: { said: CHECKING, sockets: 2 },
      said: CHECKING,
      probes: 2,
    });
  });

  const SAY_NOTHING: [string, (t: Rig) => Promise<void>][] = [
    ["finds the file there", (t) => probed(t, "present")],
    ["answers unknown (a 409 or a 503)", (t) => probed(t, "unknown")],
    ["fails", (t) => probed(t, new Error("network down"))],
    ["runs past its deadline", async (t) => {
      t.clock.advance(PROBE_TIMEOUT_MS);
      await settle();
    }],
  ];
  for (const [name, ending] of SAY_NOTHING) {
    it(`goes on attach-only in the attach backoff, with no second GET, when its GET ${name}, and ends where the attach is answered`, async () => {
      const t = removedWhileTyping();
      await ending(t);
      const after = { said: said(t), sockets: t.net.sockets.length, probes: t.host.probes.length };
      t.clock.advance(ATTACH_RETRY_MIN_MS - 1);
      const waited = { sockets: t.net.sockets.length, probes: t.host.probes.length };
      t.clock.advance(1);
      const s = t.net.socket;
      s.deliver(hello());
      const sentAfterHello = [...s.sent];
      s.deliver(resume(1));

      expect({ after, waited, sentAfterHello, said: said(t), probes: t.host.probes.length, pushed: s.pushes().map((p) => p.updates.map((u) => u.seq)) }).toEqual({
        after: { said: CHECKING, sockets: 1, probes: 1 },
        waited: { sockets: 1, probes: 1 },
        sentAfterHello: [],
        said: { missing: false, unchecked: false, checking: false, stop: null },
        probes: 1,
        pushed: [[1]],
      });
    });
  }

  it("redials busy and a lost answer attach-only in backoff, never asking the files route again", async () => {
    const t = removedWhileTyping();
    await probed(t, "unknown");
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), errorFrame("path-busy"));
    const busy = { said: said(t), probes: t.host.probes.length, sockets: t.net.sockets.length };
    t.clock.advance(2000);
    t.net.socket.deliver(hello());
    t.net.socket.drop();
    const lost = { said: said(t), probes: t.host.probes.length, sockets: t.net.sockets.length };
    t.clock.advance(4000);

    expect({ busy, lost, sockets: t.net.sockets.length, probes: t.host.probes.length }).toEqual({
      busy: { said: CHECKING, probes: 1, sockets: 2 },
      lost: { said: CHECKING, probes: 1, sockets: 3 },
      sockets: 4,
      probes: 1,
    });
  });

  it("ends in the stop that keeps the text on move-unverified after a GET that said nothing", async () => {
    const t = removedWhileTyping();
    await probed(t, "unknown");
    const unresolved = said(t);
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), errorFrame("move-unverified"));

    expect({ unresolved, stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, text: text(t) })
      .toEqual({ unresolved: CHECKING, stop: "moved", unverified: true, text: "ab" });
  });

  it("gives a silent attach the attach-only deadline with nothing queued: given up at 8,000 ms and dialed again in backoff", async () => {
    const t = rig();
    t.pump.start();
    refuse(t);
    await probed(t, "present");
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    const s = t.net.socket;
    s.deliver(hello());
    t.clock.advance(7999);
    const before = { closed: s.closed, sockets: t.net.sockets.length };
    t.clock.advance(1);
    const at = { closed: s.closed, sockets: t.net.sockets.length };
    t.clock.advance(2 * ATTACH_RETRY_MIN_MS);

    expect({ before, at, sockets: t.net.sockets.length, said: said(t), probes: t.host.probes.length }).toEqual({
      before: { closed: false, sockets: 2 },
      at: { closed: true, sockets: 2 },
      sockets: 3,
      said: CHECKING,
      probes: 1,
    });
  });

  it("hands itself to a follow when the fresh attach after its 404 meets a redirect, which commits where the document went", async () => {
    const t = rig();
    t.pump.start();
    refuse(t);
    await probed(t, "absent");
    t.net.socket.deliver(hello(), moved(A, B, true));
    const handed = { said: said(t), following: t.pump.following(), dials: t.net.dials.slice(1) };
    t.net.socket.deliver(hello(), resume(1));

    expect({ handed, moves: t.host.moves, at: t.host.at, said: said(t) }).toEqual({
      handed: { said: { ...CHECKING, checking: false }, following: { phase: "probe", target: B, evidence: "done" }, dials: [{ via: "ws", path: A }, { via: "ws", path: B }] },
      moves: [{ from: { path: A, renames: 0 }, to: B }],
      at: { path: B, renames: 1 },
      said: { missing: false, unchecked: false, checking: false, stop: null },
    });
  });

  it("asks nothing while the page's own move takes the address away", () => {
    const t = rig();
    t.host.leavingOwnMove = true;
    const s = live(t);
    type(t, "b");
    s.deliver({ type: "removed" });
    t.pump.wake({ gapMs: 120_000, suspended: true });
    t.clock.advance(120_000);

    expect({ said: said(t), probes: t.host.probes.length, sockets: t.net.sockets.length, closed: s.closed, text: text(t) })
      .toEqual({ said: CHECKING, probes: 0, sockets: 1, closed: true, text: "ab" });
  });

  it("marks a replica that names no epoch missing once it proves the file gone", async () => {
    const r = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: "a",
      authorityEpoch: null, authorityVersion: null, mtimeNs: "100", maxEditableBytes: 2097152,
    }, "c1");
    const t = rig(r);
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), { type: "removed" });
    const asked = { said: said(t), probes: t.host.probes.length };
    await probed(t, "absent");
    refuse(t);

    expect({ asked, said: said(t), text: text(t) }).toEqual({ asked: { said: CHECKING, probes: 1 }, said: MISSING, text: "ab" });
  });
});

describe("an absence check over the sync route", () => {
  /// A pump on the sync route alone whose carry exchange, after "b" is typed, meets `removed` once its attach is answered.
  async function removedOverSync(): Promise<Rig> {
    const t = syncRig();
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    reply(t.net.sync, [hello(), resume(1), ...diskState(), { type: "removed" }]);
    await settle();
    return t;
  }

  it("marks the file missing only once the fresh attach after the GET's 404 is refused, sending it over the same route and carrying nothing", async () => {
    const t = await removedOverSync();
    const asked = { said: said(t), probes: t.host.probes.length, syncs: t.net.syncs.length };
    await probed(t, "absent");
    const fresh = t.net.sync.body;
    const afterGet = { said: said(t), syncs: t.net.syncs.length };
    reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
    await settle();

    expect({ asked, afterGet, fresh: { push: fresh.push, flush: fresh.flush }, said: said(t), text: text(t) }).toEqual({
      asked: { said: CHECKING, probes: 1, syncs: 2 },
      afterGet: { said: CHECKING, syncs: 3 },
      fresh: { push: undefined, flush: undefined },
      said: MISSING,
      text: "ab",
    });
  });

  it("ends where the attach after a GET that found the file there resumes at the address, with no second GET", async () => {
    const t = await removedOverSync();
    await probed(t, "present");
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    await settle();
    const attach = t.net.sync.body;
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();

    expect({ attach: { push: attach.push, flush: attach.flush }, said: said(t), probes: t.host.probes.length })
      .toEqual({ attach: { push: undefined, flush: undefined }, said: { missing: false, unchecked: false, checking: false, stop: null }, probes: 1 });
  });
});

describe("an absence check after a word that the document moved", () => {
  /// A pump at `A` whose live socket said the file is moving (`done:false`), and whose lookup at `A` was then refused: the follow hands its word to the check, whose GET is out.
  function refusedLookup(): Rig {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(moved(A, B, false));
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    refuse(t);
    return t;
  }

  const REUSED: [string, unknown][] = [
    ["a lineage snapshot of another history", snapshot("other\n", 4, "lineage", "unknown", {}, L2)],
    ["a first snapshot", snapshot("other\n", 1, "first", "unknown")],
    ["a real lost, the epoch rotated", snapshot("other\n", 1, "lost", "unknown", {}, L2)],
  ];
  for (const [name, frame] of REUSED) {
    it(`takes the stop that keeps the text, adopting nothing, when the address answers ${name} after the 404`, async () => {
      const t = refusedLookup();
      await probed(t, "absent");
      t.net.socket.deliver(hello(), frame);
      const r = t.pump.reading();

      expect({ stop: r.stop, unverified: r.unverified, missing: r.missing, text: text(t), question: t.host.r.question, stores: t.host.stores })
        .toEqual({ stop: "moved", unverified: true, missing: false, text: "ab", question: null, stores: 1 });
    });
  }

  it("resumes at the address on a gap for its epoch there after the 404, ending the check", async () => {
    const t = refusedLookup();
    await probed(t, "absent");
    t.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0));

    expect({ said: said(t), following: t.pump.following(), text: replicaDoc(t.host.r).toString() })
      .toEqual({ said: { missing: false, unchecked: false, checking: false, stop: null }, following: null, text: "ab" });
  });

  it("keeps the word through every cycle: a proof after a GET that found the file there ends in the stop that keeps the text, not missing", async () => {
    const t = refusedLookup();
    await probed(t, "present");
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    refuse(t);
    const cycled = { said: said(t), probes: t.host.probes.length };
    await probed(t, "absent");
    refuse(t);
    const r = t.pump.reading();

    expect({ cycled, stop: r.stop, unverified: r.unverified, missing: r.missing, text: text(t) })
      .toEqual({ cycled: { said: CHECKING, probes: 2 }, stop: "moved", unverified: true, missing: false, text: "ab" });
  });

  it("takes the stop that keeps the text over the sync route too, on a lineage answer after the 404", async () => {
    const t = syncRig();
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    reply(t.net.sync, [hello(), resume(1), ...diskState(), moved(A, B, false)]);
    await settle();
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    await settle();
    reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
    await settle();
    await probed(t, "absent");
    reply(t.net.sync, [hello(), snapshot("other\n", 4, "lineage", "unknown", {}, L2)]);
    await settle();
    const r = t.pump.reading();

    expect({ stop: r.stop, unverified: r.unverified, missing: r.missing, text: text(t), probes: t.host.probes.length })
      .toEqual({ stop: "moved", unverified: true, missing: false, text: "ab", probes: 1 });
  });
});
