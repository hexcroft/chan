// A pumped document whose file moves on the server: the pump follows it to its new path instead of stopping. A `moved` with `done:false` on a live attachment starts the follow at the old path; that lookup, attach-only, is answered by a redirect (`moved` with `done:true`), and the probe of the destination, attach-only too, resumes the same history there, which commits: the host moves the load in one step and the edits typed meanwhile go out at the new path, each once. An ordinary reconnect that meets a redirect follows the same way. Busy answers and lost ones redial the phase in backoff, never asking the file route. Nothing is pushed or flushed until the follow ends, on either transport. A `moved` that is no word to follow (malformed, for another path or epoch, in the wrong phase, on an attempt already replaced) proves nothing: in a follow and outside one it takes the stop that keeps the text as unverified, as does the server's own `move-unverified`. Only a well-formed frame for its attempt's path and phase on a replica that names no epoch, which has no history to follow, stops the load as a plain move does.

import { describe, expect, it } from "vitest";
import { ATTACH_RETRY_MAX_MS, ATTACH_RETRY_MIN_MS, createPump, type PumpSocket } from "./pump";
import { loadReplica, queueOf, replicaDoc, type Replica } from "./replica";
import {
  diskState,
  echo,
  errorFrame,
  FakeClock,
  FakeHost,
  FakeNet,
  hello,
  holdsStop,
  L1,
  L2,
  land,
  live,
  load,
  pushOk,
  reply,
  resume,
  sentPushes,
  settle,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import type { PushFrame } from "./wire";

const A = "docs/a.md";
const B = "docs/b.md";
const X = "1a".repeat(16);

function moved(from: string, to: string, done: boolean, extra: Record<string, unknown> = {}): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: X, done, ...extra };
}

/// A network whose sockets never open: every attach goes over the sync route.
class SyncOnlyNet extends FakeNet {
  override openSocket(): PumpSocket {
    throw new Error("no sockets here");
  }
}

/// A pump at `A` over `r`, on sockets or, with `sync`, on the sync route alone.
function at(r: Replica = load("a"), sync = false): Rig {
  const host = new FakeHost(r);
  host.at = { path: A, renames: 0 };
  const net = sync ? new SyncOnlyNet() : new FakeNet();
  const clock = new FakeClock();
  return { host, net, clock, pump: createPump(host, net, clock) };
}

/// What a follow must leave of the replica until it commits: S, T, the queue, held input, the question, the allocator, its next number, the sent and landed bounds and the retirements.
function kept(r: Replica) {
  return {
    synced: r.synced?.toString() ?? null,
    text: replicaDoc(r).toString(),
    queue: queueOf(r).map((u) => [u.client, u.seq]),
    heldInput: r.heldInput,
    question: r.question,
    clientId: r.clientId,
    nextSeq: r.nextSeq,
    held: [...r.held],
    retired: [...r.retired],
    base: r.base,
    poisoned: r.poisoned,
  };
}

function dialsSince(t: Rig, from: number) {
  return t.net.dials.slice(from);
}

/// Moves the clock until the pump dials once more, up to the follow's longest backoff.
function waitForDial(t: Rig): void {
  const dials = t.net.dials.length;
  for (let waited = 0; waited < ATTACH_RETRY_MAX_MS && t.net.dials.length === dials; waited += 100) t.clock.advance(100);
}

/// A live socket at `A` with `ab` landed, then `c` pushed and left unanswered when the server says the document moved to `B`.
function movedWhileTyping(): { t: Rig; pushedC: PushFrame } {
  const t = at();
  const s = live(t);
  type(t, "b");
  land(s);
  type(t, "c");
  const pushedC = s.lastPush();
  s.deliver(moved(A, B, false));
  return { t, pushedC };
}

describe("a file moved under a live socket", () => {
  it("follows it: a lookup at the old path, the probe of the redirect's destination, one commit there, and every edit typed meanwhile lands once at the new path", () => {
    const { t, pushedC } = movedWhileTyping();
    const before = kept(t.host.r);
    const first = t.net.sockets[0]!;
    type(t, "d");
    const following = { closed: first.closed, dials: dialsSince(t, 0), kept: kept(t.host.r) };

    t.clock.advance(ATTACH_RETRY_MIN_MS);
    expect(dialsSince(t, 1)).toEqual([{ via: "ws", path: A }]);
    const lookup = t.net.socket;
    lookup.deliver(hello(), moved(A, B, true));
    expect(dialsSince(t, 2)).toEqual([{ via: "ws", path: B }]);
    const probe = t.net.socket;
    const query = probe.query;
    probe.deliver(hello());
    const beforeProof = { lookupSent: lookup.sent, probeSent: [...probe.sent], moves: [...t.host.moves] };
    probe.deliver(echo(pushedC));
    const afterProof = { moves: t.host.moves, at: t.host.at, pushed: probe.pushes().map((p) => p.updates.map((u) => u.seq)) };
    land(probe);

    expect({ following, query, beforeProof, afterProof, text: text(t), queue: queueOf(t.host.r).length, question: t.host.r.question, status: t.pump.reading().status, stop: t.pump.reading().stop })
      .toEqual({
        following: { closed: true, dials: [{ via: "ws", path: A }], kept: { ...before, text: "abcd", queue: [["c1", 2], ["c1", 3]], nextSeq: 4, held: expect.any(Array) } },
        query: { client: "c1", epoch: L1, version: 2, base_sha256: expect.any(String) },
        beforeProof: { lookupSent: [], probeSent: [], moves: [] },
        afterProof: { moves: [{ from: { path: A, renames: 0 }, to: B }], at: { path: B, renames: 1 }, pushed: [[3]] },
        text: "abcd",
        queue: 0,
        question: null,
        status: "saved",
        stop: null,
      });
  });

  it("leaves the replica as it was while it follows: no stop, no question, nothing dropped, retired or renumbered", () => {
    const { t } = movedWhileTyping();
    const followed = kept(t.host.r);
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    expect(dialsSince(t, 1)).toEqual([{ via: "ws", path: A }]);
    const before = kept(movedWhileTypingBefore());

    expect({ followed, stopped: t.host.r.stopped, stores: t.host.stores }).toEqual({ followed: before, stopped: null, stores: 0 });
  });

  it("over the sync route: each lookup and probe is its own exchange, carrying no push and asking no flush, and the commit carries the edits at the new path", async () => {
    const t = at(load("a"), true);
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    const carried = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(carried), pushOk(2), moved(A, B, false)]);
    await settle();
    type(t, "c");
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    await settle();
    expect(dialsSince(t, 2)).toEqual([{ via: "sync", path: A }]);
    const lookup = t.net.sync.body;
    reply(t.net.sync, [hello(), moved(A, B, true)]);
    await settle();
    expect(dialsSince(t, 3)).toEqual([{ via: "sync", path: B }]);
    const probe = t.net.sync.body;
    reply(t.net.sync, [hello(), resume(2), ...diskState()]);
    await settle();
    const committed = { moves: t.host.moves, at: t.host.at };
    const next = t.net.syncs.slice(4).map((c) => ({ push: c.body.push?.updates.map((u) => u.seq) ?? null }));
    const dials = dialsSince(t, 4);

    expect({ lookup, probe, committed, next, dials }).toEqual({
      lookup: { path: "n.md", w: "w1", client: "c1", epoch: L1, version: 2, base_sha256: expect.any(String) },
      probe: { path: "n.md", w: "w1", client: "c1", epoch: L1, version: 2, base_sha256: expect.any(String) },
      committed: { moves: [{ from: { path: A, renames: 0 }, to: B }], at: { path: B, renames: 1 } },
      next: [{ push: [2] }],
      dials: [{ via: "sync", path: B }],
    });
  });

  it("sends nothing on a follow's sockets after their hello, with edits queued", () => {
    const { t } = movedWhileTyping();
    type(t, "d");
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    expect(dialsSince(t, 1)).toEqual([{ via: "ws", path: A }]);
    const lookup = t.net.socket;
    lookup.deliver(hello());
    t.clock.advance(100);
    t.pump.kick();
    const sentAfterHello = [...lookup.sent];
    lookup.deliver(moved(A, B, true));
    expect(dialsSince(t, 2)).toEqual([{ via: "ws", path: B }]);
    const probe = t.net.socket;
    probe.deliver(hello());
    t.clock.advance(100);
    t.pump.kick();

    expect({ sentAfterHello, probeSent: probe.sent, pushes: sentPushes(t), syncs: t.net.syncs.length, queued: queueOf(t.host.r).map((u) => u.seq) })
      .toEqual({ sentAfterHello: [], probeSent: [], pushes: 2, syncs: 0, queued: [2, 3] });
  });
});

describe("a reconnect that meets a redirect", () => {
  for (const sync of [false, true]) {
    it(`follows it like a live move ${sync ? "over the sync route" : "on a socket"}: the probe of the destination resumes there and commits once`, async () => {
      const t = at(load("a"), sync);
      t.pump.start();
      if (sync) reply(t.net.sync, [hello(), moved(A, B, true)]);
      else t.net.socket.deliver(hello(), moved(A, B, true));
      await settle();
      expect(dialsSince(t, 1)).toEqual([{ via: sync ? "sync" : "ws", path: B }]);
      if (sync) reply(t.net.sync, [hello(), resume(1), ...diskState()]);
      else t.net.socket.deliver(hello(), resume(1));
      await settle();
      type(t, "b");
      await settle();

      expect({ moves: t.host.moves, at: t.host.at, pushes: sync ? t.net.sync.body.push?.updates.length : t.net.socket.pushes().length })
        .toEqual({ moves: [{ from: { path: A, renames: 0 }, to: B }], at: { path: B, renames: 1 }, pushes: 1 });
    });
  }
});

describe("a move held busy longer than a second", () => {
  it("on a socket: each path-busy redials the old path in backoff, never asking the file route, and the redirect after it is followed", () => {
    const { t, pushedC } = movedWhileTyping();
    const busyDials: string[] = [];
    for (let i = 0; i < 3; i += 1) {
      waitForDial(t);
      busyDials.push(t.net.dials[t.net.dials.length - 1]!.path!);
      const s = t.net.socket;
      s.deliver(hello(), errorFrame("path-busy", "path busy"));
      s.drop(1008);
    }
    const whileBusy = { probes: t.host.probes.length, missing: t.pump.reading().missing, stop: t.pump.reading().stop };
    waitForDial(t);
    t.net.socket.deliver(hello(), moved(A, B, true));
    expect(dialsSince(t, 5)).toEqual([{ via: "ws", path: B }]);
    t.net.socket.deliver(hello(), echo(pushedC));

    expect({ busyDials, whileBusy, moves: t.host.moves.length, at: t.host.at })
      .toEqual({ busyDials: [A, A, A], whileBusy: { probes: 0, missing: false, stop: null }, moves: 1, at: { path: B, renames: 1 } });
  });

  it("over the sync route: a 503 redials the old path in backoff, never asking the file route, and the redirect after it is followed", async () => {
    const t = at(load("a"), true);
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState(), moved(A, B, false)]);
    await settle();
    const statuses: number[] = [];
    for (let i = 0; i < 3; i += 1) {
      const n = t.net.syncs.length;
      waitForDial(t);
      expect(t.net.syncs.length).toBe(n + 1);
      t.net.sync.resolve({ status: 503, body: { error: "path_busy" } });
      await settle();
      statuses.push(503);
    }
    waitForDial(t);
    reply(t.net.sync, [hello(), moved(A, B, true)]);
    await settle();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();

    expect({ dials: t.net.dials.map((d) => d.path), probes: t.host.probes.length, moves: t.host.moves.length, at: t.host.at })
      .toEqual({ dials: [A, A, A, A, A, B], probes: 0, moves: 1, at: { path: B, renames: 1 } });
  });
});

describe("a follow's socket that does not answer", () => {
  it("is given up at the follow's deadline and the old path dialed again, though nothing is owed the server", () => {
    const t = at();
    const s = live(t);
    s.deliver(moved(A, B, false));
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    expect(dialsSince(t, 1)).toEqual([{ via: "ws", path: A }]);
    const silent = t.net.socket;
    t.clock.advance(7_999);
    const early = { closed: silent.closed, dials: t.net.dials.length };
    t.clock.advance(1);
    const late = { closed: silent.closed };
    waitForDial(t);

    expect({ early, late, next: dialsSince(t, 2) }).toEqual({ early: { closed: false, dials: 2 }, late: { closed: true }, next: [{ via: "ws", path: A }] });
  });
});

describe("a move that is no word to follow", () => {
  /// A follow under way at its lookup's socket, which has said hello.
  function atLookup(): Rig {
    const { t } = movedWhileTyping();
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    expect(dialsSince(t, 1)).toEqual([{ via: "ws", path: A }]);
    t.net.socket.deliver(hello());
    return t;
  }

  /// A follow under way at its probe's socket of `B`, which has said hello.
  function atProbe(): Rig {
    const t = atLookup();
    t.net.socket.deliver(moved(A, B, true));
    expect(dialsSince(t, 2)).toEqual([{ via: "ws", path: B }]);
    t.net.socket.deliver(hello());
    return t;
  }

  const unverifiedStop = (t: Rig) => ({ stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, moves: t.host.moves, text: text(t), stores: t.host.stores });
  const STOPPED = { stop: "moved", unverified: true, moves: [], text: "abc", stores: 1 };

  it.each([
    ["for another epoch", moved(A, B, true, { epoch: L2 })],
    ["from another path", moved("docs/z.md", B, true)],
    ["with no intent", moved(A, B, true, { intent_id: undefined })],
    ["with an intent not in lowercase hex", moved(A, B, true, { intent_id: "1A".repeat(16) })],
    ["to the path it came from", moved(A, A, true)],
    ["to a path that is not canonical", moved(A, "docs/../b.md", true)],
    ["with done not a boolean", moved(A, B, true, { done: "true" })],
    ["with done:false as a first answer", moved(A, B, false)],
  ])("answering the lookup %s takes the unverified stop and dials nothing more", (_what, frame) => {
    const t = atLookup();
    const dials = t.net.dials.length;
    t.net.socket.deliver(frame);
    t.clock.advance(60_000);

    expect({ ...unverifiedStop(t), dials: t.net.dials.length }).toEqual({ ...STOPPED, dials });
  });

  it.each([
    ["for another epoch", moved(B, "docs/c.md", true, { epoch: L2 })],
    ["from the old path rather than the probed one", moved(A, "docs/c.md", true)],
    ["with done:false", moved(B, "docs/c.md", false)],
  ])("answering the probe %s takes the unverified stop and dials nothing more", (_what, frame) => {
    const t = atProbe();
    const dials = t.net.dials.length;
    t.net.socket.deliver(frame);
    t.clock.advance(60_000);

    expect({ ...unverifiedStop(t), dials: t.net.dials.length }).toEqual({ ...STOPPED, dials });
  });

  it("from a socket the follow already replaced is dropped: the lookup's own answer decides", () => {
    const { t, pushedC } = movedWhileTyping();
    const first = t.net.sockets[0]!;
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    expect(dialsSince(t, 1)).toEqual([{ via: "ws", path: A }]);
    first.deliver(moved(A, "docs/c.md", true, { intent_id: "2b".repeat(16) }));
    const lookup = t.net.socket;
    lookup.deliver(hello(), moved(A, B, true));
    t.net.socket.deliver(hello(), echo(pushedC));

    expect({ dials: t.net.dials.map((d) => d.path), moves: t.host.moves, stop: t.pump.reading().stop })
      .toEqual({ dials: [A, A, B], moves: [{ from: { path: A, renames: 0 }, to: B }], stop: null });
  });

  it("the server's move-unverified on an attach outside a follow stops the load as unverified, its text kept", () => {
    const t = at();
    const s = live(t);
    type(t, "b");
    s.drop();
    waitForDial(t);
    t.net.socket.deliver(hello(), errorFrame("move-unverified", "The move could not be verified."));
    const reading = t.pump.reading();

    expect({ stop: reading.stop, unverified: reading.unverified, missing: reading.missing }).toEqual({ stop: "moved", unverified: true, missing: false });
    holdsStop(t, "moved", "ab");
  });

  it("a replica that names no epoch stops on a redirect as a move stops it, its text kept, whatever fields the frame adds", () => {
    const r = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: "a",
      authorityEpoch: null, authorityVersion: null, mtimeNs: "100", maxEditableBytes: 2097152,
    }, "c1");
    const t = at(r);
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), moved(A, B, true, { path: 7 }));

    expect({ stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, dials: t.net.dials }).toEqual({ stop: "moved", unverified: false, dials: [{ via: "ws", path: A }] });
    holdsStop(t, "moved", "ab");
  });
});

describe("controls: a move outside a follow that is no word to follow", () => {
  // Each of these stops the load as a move does, as the server's bare `moved` always did: they guard the checks a word to follow must pass (its epoch, its path, its phase, its shape), whose removal would start a follow here.
  const onLive: [string, Record<string, unknown>][] = [
    ["a done:false for another epoch", moved(A, B, false, { epoch: L2 })],
    ["a done:false from another path", moved("docs/z.md", B, false)],
    ["a done:true on a live attachment", moved(A, B, true)],
    ["a done:false with no intent", moved(A, B, false, { intent_id: undefined })],
  ];
  it.each(onLive)("%s on a live socket stops the load and dials nothing more", (_what, frame) => {
    const t = at();
    const s = live(t);
    type(t, "b");
    s.deliver(frame);
    t.clock.advance(60_000);

    expect({ stop: t.pump.reading().stop, dials: t.net.dials.length, text: text(t) }).toEqual({ stop: "moved", dials: 1, text: "ab" });
  });

  const firstAnswers: [string, Record<string, unknown>][] = [
    ["a done:true for another epoch", moved(A, B, true, { epoch: L2 })],
    ["a done:true from another path", moved("docs/z.md", B, true)],
    ["a done:false", moved(A, B, false)],
  ];
  it.each(firstAnswers)("%s as the first answer to an attach stops the load and dials nothing more", (_what, frame) => {
    const t = at();
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), frame);
    t.clock.advance(60_000);

    expect({ stop: t.pump.reading().stop, dials: t.net.dials.length, text: text(t) }).toEqual({ stop: "moved", dials: 1, text: "ab" });
  });
});

describe("a move outside a follow that is no word to follow, read as unverified", () => {
  // Outside a follow a `moved` the page cannot follow (for another epoch or path, in a phase that is not its own, with any field invalid) is still a word that the document may have moved: it takes the stop that keeps the text as unverified, which no later answer retargets. Only a well-formed frame for its attempt's path and phase stops a replica that names no epoch as a plain move (above).
  const stopped = (t: Rig) => ({ stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, dials: t.net.dials.length, text: text(t) });

  it.each([
    ["a done:true", moved(A, B, true)],
    ["a done:false for another epoch", moved(A, B, false, { epoch: L2 })],
    ["a done:false from another path", moved("docs/z.md", B, false)],
    ["a done:false with no intent", moved(A, B, false, { intent_id: undefined })],
  ])("%s on a live socket takes the unverified stop", (_what, frame) => {
    const t = at();
    const s = live(t);
    type(t, "b");
    s.deliver(frame);
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: true, dials: 1, text: "ab" });
  });

  it.each([
    ["a done:false", moved(A, B, false)],
    ["a done:true for another epoch", moved(A, B, true, { epoch: L2 })],
    ["a done:true from another path", moved("docs/z.md", B, true)],
    ["a done:true to a path that is not canonical", moved(A, "docs/../b.md", true)],
    ["a moved with no fields", { type: "moved" }],
  ])("%s answering an ordinary reconnect takes the unverified stop", (_what, frame) => {
    const t = at();
    const s = live(t);
    type(t, "b");
    s.drop();
    waitForDial(t);
    t.net.socket.deliver(hello(), frame);
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: true, dials: 2, text: "ab" });
  });

  it.each([
    ["a done:false as the first answer", moved(A, B, false)],
    ["a done:true from another path", moved("docs/z.md", B, true)],
    ["a done:true with no intent", moved(A, B, true, { intent_id: undefined })],
  ])("%s takes the unverified stop on a replica that names no epoch", (_what, frame) => {
    const r = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: "a",
      authorityEpoch: null, authorityVersion: null, mtimeNs: "100", maxEditableBytes: 2097152,
    }, "c1");
    const t = at(r);
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), frame);
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: true, dials: 1, text: "ab" });
  });
});

/// A replica loaded from a read that named no version of the file: it names no epoch.
function noEpoch(): Replica {
  return loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: "a",
    authorityEpoch: null, authorityVersion: null, mtimeNs: "100", maxEditableBytes: 2097152,
  }, "c1");
}

describe("a move ahead of the hello of an attempt outside a follow, read as unverified", () => {
  // No attempt stands before its hello, so no frame there is a word to follow, but a `moved` is still a word that the document may have moved: it takes the stop that keeps the text as unverified, which no later answer retargets, never the backoff of a frame that says nothing.
  const stopped = (t: Rig) => ({ stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, dials: t.net.dials.length, text: text(t), stores: t.host.stores });

  it.each([
    ["a moved with no fields", { type: "moved" }],
    ["a done:true for the path it dialed", moved(A, B, true)],
    ["a done:false for the path it dialed", moved(A, B, false)],
  ])("%s on the first socket takes the unverified stop, its text stored and nothing dialed again", (_what, frame) => {
    const t = at();
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(frame);
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: true, dials: 1, text: "ab", stores: 1 });
  });

  it("a moved with no fields on an ordinary reconnect's socket takes the unverified stop", () => {
    const t = at();
    const s = live(t);
    type(t, "b");
    s.drop();
    waitForDial(t);
    t.net.socket.deliver({ type: "moved" });
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: true, dials: 2, text: "ab", stores: 1 });
  });

  it.each([
    ["a done:true for the path it dialed", moved(A, B, true)],
    ["a done:false for the path it dialed", moved(A, B, false)],
  ])("%s takes the unverified stop on a replica that names no epoch", (_what, frame) => {
    const t = at(noEpoch());
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(frame);
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: true, dials: 1, text: "ab", stores: 1 });
  });

  it("a moved with no fields at the head of an exchange's reply on the sync route takes the unverified stop, and no exchange follows", async () => {
    const t = at(load("a"), true);
    t.pump.start();
    type(t, "b");
    const dials = t.net.dials.length;
    reply(t.net.sync, [{ type: "moved" }]);
    await settle();
    t.clock.advance(60_000);
    await settle();

    expect(stopped(t)).toEqual({ stop: "moved", unverified: true, dials, text: "ab", stores: 1 });
  });
});

describe("controls: a well-formed move in its own phase on a replica that names no epoch", () => {
  // Each stops the load as a move does, not as unverified, on either leg of the rule: a `done:true` as the first answer to an attach, and a `done:false` on a live attachment. No answer leaves a live replica that names no epoch, so the live leg is reached by setting the replica so.
  const stopped = (t: Rig) => ({ stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, dials: t.net.dials.length });

  it("a done:true as the first answer to an attach stops the load as a move does", () => {
    const t = at(noEpoch());
    t.pump.start();
    t.net.socket.deliver(hello(), moved(A, B, true));
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: false, dials: 1 });
  });

  it("a done:false on a live attachment stops the load as a move does", () => {
    const t = at();
    const s = live(t);
    t.host.r = { ...t.host.r, base: null, synced: null };
    s.deliver(moved(A, B, false));
    t.clock.advance(60_000);

    expect(stopped(t)).toEqual({ stop: "moved", unverified: false, dials: 1 });
  });
});

/// The replica `movedWhileTyping` leaves just before its `moved` arrives: the same steps on a fresh pump, stopped short of the frame.
function movedWhileTypingBefore(): Replica {
  const t = at();
  const s = live(t);
  type(t, "b");
  land(s);
  type(t, "c");
  return t.host.r;
}
