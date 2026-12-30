// The hops a follow of a moved document takes. Only a confirmed redirect counts as a hop, so the `done:false` that started a follow and the redirect of the same intent are one; each hop's destination is probed next, attach-only, and the probe that resumes the same history commits once, from the path the follow started at to the last destination. A redirect that names an intent already confirmed, or a ninth distinct one, takes the unverified stop, the text kept. A document taken away and brought back by two intents is two hops, and the probe of the old path resumes there with nothing moved.

import { describe, expect, it } from "vitest";
import { ATTACH_RETRY_MIN_MS, createPump, type PumpSocket } from "./pump";
import {
  diskState,
  echo,
  FakeClock,
  FakeHost,
  FakeNet,
  hello,
  L1,
  land,
  live,
  load,
  pushOk,
  reply,
  resume,
  settle,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";

const A = "docs/a.md";

function intent(n: number): string {
  return n.toString(16).padStart(32, "0");
}

function redirect(from: string, to: string, id: string): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: id, done: true };
}

class SyncOnlyNet extends FakeNet {
  override openSocket(): PumpSocket {
    throw new Error("no sockets here");
  }
}

function at(sync = false): Rig {
  const host = new FakeHost(load("a"));
  host.at = { path: A, renames: 0 };
  const net = sync ? new SyncOnlyNet() : new FakeNet();
  const clock = new FakeClock();
  return { host, net, clock, pump: createPump(host, net, clock) };
}

/// Answers the newest attempt on `t`'s transport: a hello, then `frames`.
async function answer(t: Rig, sync: boolean, ...frames: unknown[]): Promise<void> {
  if (sync) reply(t.net.sync, [hello(), ...frames]);
  else t.net.socket.deliver(hello(), ...frames);
  await settle();
}

/// The path of each attach the pump made, in order.
function paths(t: Rig): (string | undefined)[] {
  return t.net.dials.map((d) => d.path);
}

/// A pump at `A` whose first attach meets a redirect to `to` with intent `id`: a reconnect after the move ended.
async function redirected(sync: boolean, to: string, id: string): Promise<Rig> {
  const t = at(sync);
  t.pump.start();
  await answer(t, sync, redirect(A, to, id));
  return t;
}

describe("a redirect chain", () => {
  for (const sync of [false, true]) {
    const leg = sync ? "over the sync route" : "on a socket";

    it(`through B to C in one redirect: one hop, the probe of C, one commit from A to C (${leg})`, async () => {
      const t = await redirected(sync, "docs/c.md", intent(1));
      expect(paths(t)).toEqual([A, "docs/c.md"]);
      await answer(t, sync, resume(1), ...diskState());

      expect({ moves: t.host.moves, at: t.host.at }).toEqual({ moves: [{ from: { path: A, renames: 0 }, to: "docs/c.md" }], at: { path: "docs/c.md", renames: 1 } });
    });

    it(`raced at B: the probe of B meets a redirect to C, which it probes and commits, once, from A (${leg})`, async () => {
      const t = await redirected(sync, "docs/b.md", intent(1));
      expect(paths(t)).toEqual([A, "docs/b.md"]);
      await answer(t, sync, redirect("docs/b.md", "docs/c.md", intent(2)));
      expect(paths(t)).toEqual([A, "docs/b.md", "docs/c.md"]);
      await answer(t, sync, resume(1), ...diskState());
      type(t, "b");
      await settle();

      expect({ moves: t.host.moves, at: t.host.at, stop: t.pump.reading().stop, text: text(t) })
        .toEqual({ moves: [{ from: { path: A, renames: 0 }, to: "docs/c.md" }], at: { path: "docs/c.md", renames: 1 }, stop: null, text: "ab" });
    });

    it(`away and back by two intents: the probe of A resumes there and nothing moves (${leg})`, async () => {
      const t = await redirected(sync, "docs/b.md", intent(1));
      await answer(t, sync, redirect("docs/b.md", A, intent(2)));
      expect(paths(t)).toEqual([A, "docs/b.md", A]);
      await answer(t, sync, resume(1), ...diskState());
      type(t, "b");
      await settle();

      expect({ moves: t.host.moves, at: t.host.at, stop: t.pump.reading().stop, sent: sync ? t.net.sync.body.push?.updates.length : t.net.socket.pushes().length, last: paths(t).at(-1) })
        .toEqual({ moves: [], at: { path: A, renames: 0 }, stop: null, sent: 1, last: A });
    });

    it(`naming an intent already confirmed takes the unverified stop and dials nothing more (${leg})`, async () => {
      const t = await redirected(sync, "docs/b.md", intent(1));
      await answer(t, sync, redirect("docs/b.md", "docs/c.md", intent(2)));
      expect(paths(t)).toEqual([A, "docs/b.md", "docs/c.md"]);
      await answer(t, sync, redirect("docs/c.md", "docs/b.md", intent(1)));
      t.clock.advance(60_000);
      await settle();

      expect({ paths: paths(t), stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, moves: t.host.moves, text: text(t) })
        .toEqual({ paths: [A, "docs/b.md", "docs/c.md"], stop: "moved", unverified: true, moves: [], text: "a" });
    });
  }
});

describe("the bound on hops", () => {
  it("counts a done:false and the redirect of its intent as one hop: eight hops in all still commit", () => {
    const t = at();
    const s = live(t);
    type(t, "b");
    land(s);
    s.deliver({ type: "moved", from: A, to: "docs/p1.md", epoch: L1, intent_id: intent(1), done: false });
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    expect(paths(t)).toEqual([A, A]);
    let from = A;
    for (let hop = 1; hop <= 8; hop += 1) {
      const to = `docs/p${hop}.md`;
      t.net.socket.deliver(hello(), redirect(from, to, intent(hop)));
      expect(paths(t).at(-1)).toBe(to);
      from = to;
    }
    t.net.socket.deliver(hello(), resume(2));

    expect({ dials: paths(t).length, moves: t.host.moves, stop: t.pump.reading().stop })
      .toEqual({ dials: 10, moves: [{ from: { path: A, renames: 0 }, to: "docs/p8.md" }], stop: null });
  });

  it("takes the unverified stop at a ninth confirmed hop, dialing nothing past the eighth destination", () => {
    const t = at();
    t.pump.start();
    let from = A;
    for (let hop = 1; hop <= 9; hop += 1) {
      const to = `docs/p${hop}.md`;
      t.net.socket.deliver(hello(), redirect(from, to, intent(hop)));
      from = to;
    }
    t.clock.advance(60_000);

    expect({ last: paths(t).at(-1), dials: paths(t).length, stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, moves: t.host.moves, text: text(t) })
      .toEqual({ last: "docs/p8.md", dials: 9, stop: "moved", unverified: true, moves: [], text: "a" });
  });

  it("keeps the hops of the follow under way: a probe's redirect is one more hop of it, so an intent first confirmed at the lookup and named again later stops it", () => {
    const t = at();
    const s = live(t);
    type(t, "b");
    land(s);
    s.deliver({ type: "moved", from: A, to: "docs/b.md", epoch: L1, intent_id: intent(1), done: false });
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    t.net.socket.deliver(hello(), redirect(A, "docs/b.md", intent(1)));
    t.net.socket.deliver(hello(), redirect("docs/b.md", "docs/c.md", intent(2)));
    t.net.socket.deliver(hello(), redirect("docs/c.md", "docs/d.md", intent(3)));
    expect(paths(t)).toEqual([A, A, "docs/b.md", "docs/c.md", "docs/d.md"]);
    t.net.socket.deliver(hello(), redirect("docs/d.md", "docs/e.md", intent(1)));

    expect({ dials: paths(t).length, stop: t.pump.reading().stop, unverified: t.pump.reading().unverified, moves: t.host.moves, text: text(t) })
      .toEqual({ dials: 5, stop: "moved", unverified: true, moves: [], text: "ab" });
  });
});

describe("the bound on hops over the sync route", () => {
  /// What each exchange posted from the `from`th on asked: the path it named, the replica's query, and whether it carried a push or asked a flush.
  function asked(t: Rig, from: number) {
    return t.net.syncs.slice(from).map((c, i) => ({
      path: t.net.dials[from + i]?.path,
      client: c.body.client,
      epoch: c.body.epoch,
      version: c.body.version,
      push: c.body.push,
      flush: c.body.flush,
    }));
  }

  /// An attach-only exchange at `path` naming the replica at version `version` of L1.
  const attachOnly = (path: string, version: number) => ({ path, client: "c1", epoch: L1, version, push: undefined, flush: undefined });

  it("counts a done:false and the redirect of its intent as one hop: eight hops in all still commit, every lookup and probe attach-only, and the next edit goes once at the last destination", async () => {
    const t = at(true);
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(t.net.sync.body.push!), pushOk(2)]);
    await settle();
    // With nothing to carry, the attach a wake brings is the exchange that hears the move.
    t.pump.wake({ gapMs: 60_000, suspended: true });
    reply(t.net.sync, [hello(), resume(2), ...diskState(), { type: "moved", from: A, to: "docs/p1.md", epoch: L1, intent_id: intent(1), done: false }]);
    await settle();
    const from = t.net.syncs.length;
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    await settle();
    expect(paths(t).slice(from)).toEqual([A]);
    let prev = A;
    for (let hop = 1; hop <= 8; hop += 1) {
      const to = `docs/p${hop}.md`;
      reply(t.net.sync, [hello(), redirect(prev, to, intent(hop))]);
      await settle();
      expect(paths(t).at(-1)).toBe(to);
      prev = to;
    }
    reply(t.net.sync, [hello(), resume(2), ...diskState()]);
    await settle();
    const follow = asked(t, from);
    type(t, "c");
    await settle();
    const after = asked(t, from + follow.length).map((a) => ({ path: a.path, seqs: a.push?.updates.map((u) => u.seq), flush: a.flush }));

    expect({ follow, moves: t.host.moves, stop: t.pump.reading().stop, after, text: text(t) }).toEqual({
      follow: [A, ...Array.from({ length: 8 }, (_, i) => `docs/p${i + 1}.md`)].map((path) => attachOnly(path, 2)),
      moves: [{ from: { path: A, renames: 0 }, to: "docs/p8.md" }],
      stop: null,
      after: [{ path: "docs/p8.md", seqs: [2], flush: undefined }],
      text: "abc",
    });
  });

  it("takes the unverified stop at a ninth confirmed hop, posting nothing past the eighth destination and keeping the text", async () => {
    const t = at(true);
    t.pump.start();
    let from = A;
    for (let hop = 1; hop <= 9; hop += 1) {
      const to = `docs/p${hop}.md`;
      reply(t.net.sync, [hello(), redirect(from, to, intent(hop))]);
      await settle();
      from = to;
    }
    t.clock.advance(60_000);
    await settle();
    type(t, "b");
    t.clock.advance(60_000);
    await settle();

    expect({
      probes: asked(t, 1),
      dials: paths(t).length,
      stop: t.pump.reading().stop,
      unverified: t.pump.reading().unverified,
      moves: t.host.moves,
      text: text(t),
    }).toEqual({
      probes: Array.from({ length: 8 }, (_, i) => attachOnly(`docs/p${i + 1}.md`, 1)),
      dials: 9,
      stop: "moved",
      unverified: true,
      moves: [],
      text: "ab",
    });
  });
});
