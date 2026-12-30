// What a follow of a moved document takes as proof. At a destination only the same history proves the document there: a resume or a `gap` for the epoch the replica names, at the exact path, the gap at or past the position the attach named and, at that very position, over the text whose hash it sent, through an engine step that answers the attach. Equal versions and equal texts prove nothing; `first`, `lineage`, a same-epoch `lost`, another epoch (checked before the engine could ask to resync), a refusal, a resume the engine ignores and a resume after the follow asked for a snapshot each take the unverified stop with nothing of the answer installed: no move, no receipt, no poison, the text kept. A resume the engine cannot place, or one a verifying load cannot check, takes the follow's one snapshot retry, whose query the hello and the exchange both judge by. A proof the host's commit refuses installs nothing either. At the old path the ordinary engine takes the answer where the address still holds the epoch, and any other history there after a word of the move is the unverified stop.

import { describe, expect, it } from "vitest";
import { ATTACH_RETRY_MIN_MS, createPump, type PumpSocket } from "./pump";
import { queueOf, requestSnapshot, type Replica } from "./replica";
import { sha256Hex } from "./sha256";
import {
  diskState,
  echo,
  errorFrame,
  FakeClock,
  FakeHost,
  FakeNet,
  hello,
  L1,
  L2,
  land,
  live,
  load,
  peerEntry,
  pushOk,
  reply,
  resume,
  settle,
  snapshot,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import type { PushFrame } from "./wire";

const A = "docs/a.md";
const B = "docs/b.md";
const X = "3c".repeat(16);

function moved(from: string, to: string, done: boolean): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: X, done };
}

/// A named snapshot at `path`.
function snap(path: string, doc: string, version: number, reset: string, landed: number | "unknown", epoch = L1): unknown {
  return snapshot(doc, version, reset, landed, { path }, epoch);
}

class SyncOnlyNet extends FakeNet {
  override openSocket(): PumpSocket {
    throw new Error("no sockets here");
  }
}

function at(r: Replica, sync: boolean): Rig {
  const host = new FakeHost(r);
  host.at = { path: A, renames: 0 };
  const net = sync ? new SyncOnlyNet() : new FakeNet();
  const clock = new FakeClock();
  return { host, net, clock, pump: createPump(host, net, clock) };
}

async function answer(t: Rig, sync: boolean, ...frames: unknown[]): Promise<void> {
  if (sync) reply(t.net.sync, [hello(), ...frames]);
  else t.net.socket.deliver(hello(), ...frames);
  await settle();
}

function lastDial(t: Rig) {
  return t.net.dials[t.net.dials.length - 1];
}

/// What the test reads of a replica a rejected answer must leave as it was: T, the landed watermarks, poison and the question.
function untouched(t: Rig) {
  return { text: text(t), held: [...t.host.r.held], poisoned: t.host.r.poisoned, question: t.host.r.question };
}

interface Following {
  t: Rig;
  /// `c`'s push, sent at `A` and never answered.
  pushedC: PushFrame | null;
}

/// A pump at `A` with `ab` landed at version 2 of L1 and, unless `clean`, `c` pushed and left unanswered when the server says the document moved to `B`; the follow's lookup at `A` is then answered by the redirect, so the probe of `B` is the attempt out.
async function toProbe(sync: boolean, clean = false): Promise<Following> {
  const t = at(load("a"), sync);
  let pushedC: PushFrame | null = null;
  if (sync) {
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    const pb = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(pb), pushOk(2)]);
    await settle();
    if (clean) t.pump.wake({ gapMs: 60_000, suspended: true });
    else {
      type(t, "c");
      pushedC = t.net.sync.body.push!;
    }
    reply(t.net.sync, [hello(), resume(2), ...diskState(), moved(A, B, false)]);
    await settle();
  } else {
    const s = live(t);
    type(t, "b");
    land(s);
    if (!clean) {
      type(t, "c");
      pushedC = s.lastPush();
    }
    s.deliver(moved(A, B, false));
  }
  t.clock.advance(ATTACH_RETRY_MIN_MS);
  expect(lastDial(t)).toEqual({ via: sync ? "sync" : "ws", path: A });
  await answer(t, sync, moved(A, B, true));
  expect(lastDial(t)).toEqual({ via: sync ? "sync" : "ws", path: B });
  return { t, pushedC };
}

/// The unverified stop after a rejected answer: the stop, nothing moved, T and every watermark as they were, nothing poisoned or asked, and nothing dialed again.
function rejected(t: Rig, before: ReturnType<typeof untouched>, dials: number) {
  t.clock.advance(60_000);
  return {
    stop: t.pump.reading().stop,
    unverified: t.pump.reading().unverified,
    moves: t.host.moves,
    replica: untouched(t),
    dials: t.net.dials.length - dials,
    before,
  };
}

function rejectedAs(before: ReturnType<typeof untouched>) {
  return { stop: "moved", unverified: true, moves: [], replica: { ...before, question: null }, dials: 0, before };
}

const S_AB = sha256Hex("ab");

describe("an answer at the destination that proves nothing", () => {
  for (const sync of [false, true]) {
    const leg = sync ? "over the sync route" : "on a socket";
    const cases: [string, () => unknown[]][] = [
      ["a lineage snapshot of another epoch at the queried version", () => [snap(B, "zz", 2, "lineage", 0, L2)]],
      ["a lineage snapshot of the same epoch", () => [snap(B, "zz", 3, "lineage", 0)]],
      ["a first snapshot", () => [snap(B, "abc", 0, "first", 0)]],
      ["a same-epoch lost", () => [snap(B, "abc", 3, "lost", "unknown")]],
      ["a rotated lost of a new epoch", () => [snap(B, "abc", 0, "lost", "unknown", L2)]],
      ["a gap of another epoch over equal text", () => [snap(B, "abc", 7, "gap", 2, L2)]],
      ["a gap of another epoch at the queried version over S", () => [snap(B, "ab", 2, "gap", 1, L2)]],
      ["a gap for the epoch naming another path", () => [snap("docs/c.md", "abcX", 4, "gap", 2)]],
      ["a gap below the queried position, with a plausible receipt", () => [snap(B, "a", 1, "gap", 2)]],
      ["a gap at the queried position over another text", () => [snap(B, "aZ", 2, "gap", 2)]],
      ["a resume of another epoch at the queried version", () => [resume(2, L2)]],
      ["a resume of another epoch at another version, ahead of any resync", () => [resume(5, L2)]],
      ["a resume whose changes no writer made", () => [{ type: "updates", version: 2, epoch: L1, updates: [{ clientID: "p", changes: "garbage" }] }]],
      ["a refusal of the attach", () => [errorFrame("attach-failed")]],
      ["the server's move-unverified", () => [errorFrame("move-unverified")]],
      ["a frame no attach is answered by", () => [{ type: "flush", dirty: false }]],
    ];
    for (const [what, frames] of cases) {
      it(`${what} takes the unverified stop and installs nothing of it (${leg})`, async () => {
        const { t } = await toProbe(sync);
        const before = untouched(t);
        const dials = t.net.dials.length;
        await answer(t, sync, ...frames());

        expect(rejected(t, before, dials)).toEqual(rejectedAs(before));
      });
    }

    it(`a resume the engine ignores, while a reset the replica asked for is pending, takes the unverified stop (${leg})`, async () => {
      const { t } = await toProbe(sync);
      t.host.apply(requestSnapshot(t.host.r));
      const before = untouched(t);
      // The probe the drive dials again asks for the snapshot the replica wants.
      t.pump.wake({ gapMs: 60_000, suspended: true });
      await settle();
      expect(lastDial(t)).toEqual({ via: sync ? "sync" : "ws", path: B });
      const dials = t.net.dials.length;
      await answer(t, sync, resume(2));

      expect(rejected(t, before, dials)).toEqual(rejectedAs(before));
    });
  }

  it("a lineage snapshot of other text over a clean queue: the engine would adopt it, so nothing of it is installed before it is judged", async () => {
    const { t } = await toProbe(false, true);
    const before = untouched(t);
    const dials = t.net.dials.length;
    await answer(t, false, snap(B, "zz", 2, "lineage", 1, L2));

    expect(rejected(t, before, dials)).toEqual(rejectedAs(before));
  });
});

describe("an answer at the destination that proves the document there", () => {
  for (const sync of [false, true]) {
    const leg = sync ? "over the sync route" : "on a socket";

    it(`a gap past the queried position, from a tail the server no longer keeps, commits and takes its receipt and the peer edit (${leg})`, async () => {
      const { t } = await toProbe(sync);
      await answer(t, sync, snap(B, "abcX", 4, "gap", 2));

      expect({ moves: t.host.moves, text: text(t), base: t.host.r.base, queue: queueOf(t.host.r).length, stop: t.pump.reading().stop })
        .toEqual({ moves: [{ from: { path: A, renames: 0 }, to: B }], text: "abcX", base: { epoch: L1, version: 4 }, queue: 0, stop: null });
    });

    it(`a gap at the queried position over the hash the attach sent commits, and the edit it lacks goes out at the destination (${leg})`, async () => {
      const { t } = await toProbe(sync);
      await answer(t, sync, snap(B, "ab", 2, "gap", 1), ...diskState());
      await settle();
      const pushed = sync ? t.net.sync.body.push : t.net.socket.lastPush();

      expect({ moves: t.host.moves, text: text(t), pushed: pushed?.updates.map((u) => u.seq), at: lastDial(t)?.path })
        .toEqual({ moves: [{ from: { path: A, renames: 0 }, to: B }], text: "abc", pushed: [2], at: B });
    });

    it(`a resume at the wrong position takes the one snapshot retry, whose query the hello and the exchange judge the next answer by (${leg})`, async () => {
      const { t } = await toProbe(sync);
      const dials = t.net.dials.length;
      await answer(t, sync, resume(5));
      expect(t.net.dials.slice(dials)).toEqual([{ via: sync ? "sync" : "ws", path: B }]);
      const retried = sync ? t.net.sync.body.snapshot : t.net.socket.query.snapshot;
      const untouchedBefore = untouched(t);
      await answer(t, sync, snap(B, "ab", 2, "gap", 1), ...diskState());

      expect({ retried, untouchedBefore: untouchedBefore.text, moves: t.host.moves, text: text(t), stop: t.pump.reading().stop })
        .toEqual({ retried: 1, untouchedBefore: "abc", moves: [{ from: { path: A, renames: 0 }, to: B }], text: "abc", stop: null });
    });

    it(`once the snapshot retry is taken, a resume answers nothing, though the replica asks for no snapshot itself (${leg})`, async () => {
      const { t } = await toProbe(sync);
      await answer(t, sync, resume(5));
      expect(lastDial(t)).toEqual({ via: sync ? "sync" : "ws", path: B });
      const before = untouched(t);
      const dials = t.net.dials.length;
      const own = t.host.r.pendingReset;
      await answer(t, sync, resume(2));

      expect({ own, ...rejected(t, before, dials) }).toEqual({ own: false, ...rejectedAs(before) });
    });

    it(`a clean load that verifies its text meets a gap of other text at the destination: the commit asks, keeping T (${leg})`, async () => {
      const t = at(load("a"), sync);
      t.host.verifyText = "a";
      t.pump.start();
      await answer(t, sync, moved(A, B, true));
      expect(lastDial(t)).toEqual({ via: sync ? "sync" : "ws", path: B });
      await answer(t, sync, snap(B, "aX", 2, "gap", 0), ...diskState());

      expect({ moves: t.host.moves, text: text(t), question: t.host.r.question?.theirs.text.toString(), verified: t.host.verifiedCalls })
        .toEqual({ moves: [{ from: { path: A, renames: 0 }, to: B }], text: "a", question: "aX", verified: 1 });
    });
  }

  it("a commit the host refuses as no longer standing installs nothing of the proof", async () => {
    const { t } = await toProbe(false);
    t.host.moveAnswer = "lost";
    const before = untouched(t);
    await answer(t, false, snap(B, "abcX", 4, "gap", 2));

    expect({ moves: t.host.moves.length, at: t.host.at, replica: untouched(t), base: t.host.r.base })
      .toEqual({ moves: 1, at: { path: A, renames: 0 }, replica: before, base: { epoch: L1, version: 2 } });
  });

  it("a commit a hold defers installs nothing, and the probe dialed after it commits", async () => {
    const { t } = await toProbe(false);
    t.host.moveAnswer = "held";
    const before = untouched(t);
    const dials = t.net.dials.length;
    await answer(t, false, snap(B, "abcX", 4, "gap", 2));
    const deferred = { replica: untouched(t), at: t.host.at, again: t.net.dials.slice(dials) };
    t.host.moveAnswer = "moved";
    await answer(t, false, snap(B, "abcX", 4, "gap", 2));

    expect({ deferred, moves: t.host.moves.length, at: t.host.at, text: text(t) })
      .toEqual({ deferred: { replica: before, at: { path: A, renames: 0 }, again: [{ via: "ws", path: B }] }, moves: 2, at: { path: B, renames: 1 }, text: "abcX" });
  });
});

describe("an answer at the old path", () => {
  /// A follow under way at its lookup of `A`, after a `done:false`.
  async function atLookup(sync: boolean, clean = false): Promise<Rig> {
    const t = at(load("a"), sync);
    if (sync) {
      t.pump.start();
      reply(t.net.sync, [hello(), resume(1), ...diskState()]);
      await settle();
      type(t, "b");
      reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(t.net.sync.body.push!), pushOk(2)]);
      await settle();
      // The exchange the move cuts short: the carry of `c`, or with nothing to carry an attach a wake brings.
      if (clean) t.pump.wake({ gapMs: 60_000, suspended: true });
      else type(t, "c");
      reply(t.net.sync, [hello(), resume(2), ...diskState(), moved(A, B, false)]);
      await settle();
    } else {
      const s = live(t);
      type(t, "b");
      land(s);
      if (!clean) type(t, "c");
      s.deliver(moved(A, B, false));
    }
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    const via = sync ? "sync" : "ws";
    expect(t.net.dials).toEqual(Array.from({ length: sync ? 4 : 2 }, () => ({ via, path: A })));
    return t;
  }

  for (const sync of [false, true]) {
    const leg = sync ? "over the sync route" : "on a socket";

    it(`a resume for the epoch is a move that did not happen: the ordinary engine takes it there, nothing moves, and the edits go out at the old path (${leg})`, async () => {
      const t = await atLookup(sync);
      await answer(t, sync, resume(2), ...diskState());
      await settle();
      const pushed = sync ? t.net.sync.body.push : t.net.socket.lastPush();

      expect({ moves: t.host.moves, at: lastDial(t)?.path, pushed: pushed?.updates.map((u) => u.seq), stop: t.pump.reading().stop })
        .toEqual({ moves: [], at: A, pushed: [2], stop: null });
    });

    it(`a same-epoch lost over an equal text is the ordinary engine's: it adopts T there, asking nothing (${leg})`, async () => {
      const t = await atLookup(sync, true);
      await answer(t, sync, snap(A, "ab", 3, "lost", "unknown"), ...diskState());

      expect({ moves: t.host.moves, text: text(t), base: t.host.r.base, question: t.host.r.question, stop: t.pump.reading().stop })
        .toEqual({ moves: [], text: "ab", base: { epoch: L1, version: 3 }, question: null, stop: null });
    });

    const foreign: [string, unknown][] = [
      ["a first snapshot", snap(A, "other", 0, "first", 0)],
      ["a lineage snapshot of another epoch", snap(A, "other", 0, "lineage", 0, L2)],
      ["a rotated lost of a new epoch", snap(A, "abc", 0, "lost", "unknown", L2)],
    ];
    for (const [what, frame] of foreign) {
      it(`${what}, after the server said the document moved, takes the unverified stop with nothing adopted (${leg})`, async () => {
        const t = await atLookup(sync);
        const before = untouched(t);
        const dials = t.net.dials.length;
        await answer(t, sync, frame);

        expect(rejected(t, before, dials)).toEqual(rejectedAs(before));
      });
    }
  }

  it("a peer's edit in a resume for the epoch lands with the queue rebased, at the old path", async () => {
    const t = await atLookup(false);
    t.net.socket.deliver(hello(), resume(2, L1, [peerEntry(2, { from: 0, insert: "P" })]));

    expect({ moves: t.host.moves, text: text(t), base: t.host.r.base }).toEqual({ moves: [], text: "Pabc", base: { epoch: L1, version: 3 } });
  });
});

describe("the hash a gap at the queried position is judged by", () => {
  it("is the one the attach sent", async () => {
    const { t } = await toProbe(false);
    expect(t.net.socket.query.base_sha256).toBe(S_AB);
  });
});
