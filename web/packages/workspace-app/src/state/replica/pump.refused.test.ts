import { describe, expect, it } from "vitest";
import { PROBE_TIMEOUT_MS } from "./pump";
import {
  answer,
  diskState,
  echo,
  errorFrame,
  flushFrame,
  hello,
  pushOk,
  reply,
  resume,
  rig,
  settle,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";

/// A started pump with one edit queued whose current socket answers its attach with `attach-failed`.
function refusedOverSocket(): Rig {
  const t = rig();
  t.pump.start();
  type(t, "b");
  refuse(t);
  return t;
}

function refuse(t: Rig): void {
  const s = t.net.socket;
  s.deliver(hello(), errorFrame("attach-failed", "the file was removed"));
  expect(s.closed).toBe(true);
}

async function probed(t: Rig, found: "present" | "absent" | "unknown" | Error): Promise<void> {
  const probe = t.host.probes[t.host.probes.length - 1];
  if (found instanceof Error) probe.reject(found);
  else probe.resolve(found);
  await settle();
}

function attachesAgainIn(t: Rig, ms: number): void {
  const before = t.net.sockets.length;
  t.clock.advance(ms - 1);
  expect(t.net.sockets).toHaveLength(before);
  t.clock.advance(1);
  expect(t.net.sockets).toHaveLength(before + 1);
}

describe("a refused attach", () => {
  it("probes the file once and dials nothing while the probe is out", () => {
    const t = refusedOverSocket();
    expect(t.host.probes).toHaveLength(1);
    expect(t.host.r.poisoned).toBe(false);
    type(t, "c");
    t.clock.advance(7999);
    expect(t.net.sockets).toHaveLength(1);
    expect(t.net.syncs).toHaveLength(0);
  });

  it("aborts a probe still out at its deadline, counts it unknown and attaches again on its backoff", async () => {
    const t = refusedOverSocket();
    const { signal } = t.host.probes[0];
    t.clock.advance(7999);
    expect(signal?.aborted).toBe(false);
    t.clock.advance(1);
    expect(signal?.aborted).toBe(true);
    attachesAgainIn(t, 1000);
    // An answer the deadline overtook changes nothing.
    await probed(t, "absent");
    expect(t.pump.reading().missing).toBe(false);
    expect(t.host.stores).toBe(0);
    expect(t.net.socket.closed).toBe(false);
  });

  it("keeps the tab unsettled and not saved while the probe is out, with nothing queued", async () => {
    const t = rig();
    t.pump.start();
    refuse(t);
    expect(t.pump.settledNow()).toBe(false);
    expect(t.pump.reading().status).not.toBe("saved");
    await probed(t, "present");
    // A file there may still be refused: only the attach the check sends next settles it.
    expect([t.pump.settledNow(), t.pump.reading().status === "saved"]).toEqual([false, false]);
    attachesAgainIn(t, 1000);
    answer(t);
    expect(t.pump.settledNow()).toBe(true);
    expect(t.pump.reading().status).toBe("saved");
  });

  const ENDED: [string, (t: Rig) => void][] = [
    ["a newer attempt", (t) => t.pump.wake({ gapMs: 4000, suspended: false })],
    ["a freeze", (t) => t.pump.freeze()],
    ["retirement", (t) => t.pump.retire()],
  ];
  for (const [name, end] of ENDED) {
    it(`aborts the probe when ${name} ends its attempt`, () => {
      const t = refusedOverSocket();
      const { signal } = t.host.probes[0];
      end(t);
      expect(signal?.aborted).toBe(true);
    });
  }

  it("takes nothing from a probe answered after the host's binding is gone", async () => {
    const t = refusedOverSocket();
    t.host.bound = false;
    await probed(t, "absent");
    expect(t.pump.reading().missing).toBe(false);
    expect(t.host.stores).toBe(0);
  });

  it("attaches again in backoff while the file is present or its state unknown, doubling", async () => {
    const t = refusedOverSocket();
    await probed(t, "present");
    attachesAgainIn(t, 1000);
    refuse(t);
    await probed(t, "unknown");
    attachesAgainIn(t, 2000);
    refuse(t);
    await probed(t, new Error("probe failed"));
    attachesAgainIn(t, 4000);
    expect(t.pump.reading().missing).toBe(false);
    expect(t.host.stores).toBe(0);
  });

  it("enters missing only when the fresh attach after a current 404 is refused: stored at once, nothing dialed again", async () => {
    const t = refusedOverSocket();
    await probed(t, "absent");
    // The 404 alone proves nothing: the fresh attach it entitles goes at once, and only its refusal does.
    expect([t.pump.reading().missing, t.net.sockets.length, t.host.stores]).toEqual([false, 2, 0]);
    refuse(t);
    expect(t.pump.reading()).toMatchObject({ missing: true, status: "offline" });
    expect(t.host.stores).toBe(1);
    expect(text(t)).toBe("ab");
    type(t, "c");
    t.clock.advance(120_000);
    t.pump.wake({ gapMs: 120_000, suspended: true });
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.syncs).toHaveLength(0);
  });

  it("probes the same way after a sync attach-failed", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.drop();
    reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
    await settle();
    expect(t.host.probes).toHaveLength(1);
    const posted = t.net.syncs.length;
    await probed(t, "absent");
    // The fresh attach after the 404 goes over the route that was refused, with no socket first.
    expect([t.pump.reading().missing, t.net.syncs.length - posted, t.net.sockets.length]).toEqual([false, 1, 1]);
    expect(t.net.sync.body.push).toBeUndefined();
    reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
    await settle();
    expect(t.pump.reading().missing).toBe(true);
  });

  it("takes nothing from a probe a newer attempt overtook, though the newer attempt's own probe is out", async () => {
    const t = refusedOverSocket();
    const first = t.host.probes[0];
    t.pump.wake({ gapMs: 4000, suspended: false });
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.socket.closed).toBe(false);
    refuse(t);
    expect(t.host.probes).toHaveLength(2);
    first.resolve("absent");
    await settle();
    expect(t.pump.reading()).toMatchObject({ missing: false, unchecked: true });
    expect([t.host.probes[1].signal.aborted, t.host.stores]).toEqual([false, 0]);
    await probed(t, "absent");
    expect(t.pump.reading()).toMatchObject({ missing: false, unchecked: true });
    refuse(t);
    expect(t.pump.reading()).toMatchObject({ missing: true, unchecked: false });
  });

  it("answers a Save waiting on the refusal unknown whatever the check finds, the check having cut its exchange short", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const saved = t.pump.save();
    reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
    await settle();
    expect(t.pump.reading().status).not.toBe("saved");
    await probed(t, "absent");
    reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
    await settle();
    // The check cut the Save's exchange short, so whether it wrote is unknown; the check's own proof is the pump's word that the file is gone.
    expect([await saved, t.pump.reading().missing]).toEqual(["unknown", true]);

    const u = rig();
    u.pump.start();
    const unsure = u.pump.save();
    reply(u.net.sync, [hello(), errorFrame("attach-failed"), flushFrame(false)]);
    await settle();
    await probed(u, "present");
    expect(await unsure).toBe("unknown");
  });

  it("turns an unchecked file into a missing one only when the fresh attach after a current 404 is refused", async () => {
    const t = rig();
    t.pump.start();
    refuse(t);
    await probed(t, "unknown");
    expect(t.pump.settledNow()).toBe(false);
    t.clock.advance(1000);
    refuse(t);
    await probed(t, "absent");
    expect(t.pump.reading()).toMatchObject({ missing: false, unchecked: true });
    refuse(t);
    expect(t.pump.reading()).toMatchObject({ missing: true, unchecked: false, status: "offline" });
    expect(t.pump.settledNow()).toBe(false);
  });

  it("starts the check on a removed frame, storing the text at once, and enters missing once the attach after its 404 is refused", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), { type: "removed" });
    // The word starts the same check a refusal does, with the text stored at once.
    expect(t.host.probes).toHaveLength(1);
    expect([t.pump.reading().missing, t.host.stores]).toEqual([false, 1]);
    expect(t.net.socket.closed).toBe(true);
    await probed(t, "absent");
    refuse(t);
    expect([t.pump.reading().missing, t.host.stores]).toEqual([true, 2]);
  });
});

describe("a refused attach while the sync route leads", () => {
  /// No socket ever opens, and the sync route answered an attach whole: it is the transport that last answered.
  async function syncLed(): Promise<Rig> {
    const t = rig();
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    expect(t.pump.reading().status).toBe("saved");
    return t;
  }

  for (const found of ["present", "unknown"] as const) {
    it(`waits for the attach's backoff, doubling, with an edit owed, when the check answers ${found}`, async () => {
      const t = await syncLed();
      type(t, "b");
      expect(t.net.syncs).toHaveLength(2);
      for (const backoff of [1000, 2000, 4000]) {
        reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
        await settle();
        await probed(t, found);
        const counts = [t.net.sockets.length, t.net.syncs.length];
        t.clock.advance(backoff - 1);
        await settle();
        expect([backoff, t.net.sockets.length, t.net.syncs.length]).toEqual([backoff, ...counts]);
        // The attach is tried again on a socket, which fails before its hello, and the sync route takes it, attaching only.
        t.clock.advance(1);
        expect(t.net.sockets).toHaveLength(counts[0] + 1);
        t.net.socket.drop();
        expect(t.net.syncs).toHaveLength(counts[1] + 1);
        expect(t.net.sync.body.push).toBeUndefined();
      }
    });
  }

  it("waits for the attach's backoff when the refusal came over a socket that dialed between exchanges", async () => {
    const t = await syncLed();
    type(t, "b");
    const push = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(push), pushOk(2)]);
    await settle();
    t.clock.advance(1000);
    const s = t.net.socket;
    expect(s.closed).toBe(false);
    type(t, "c");
    const counts = [t.net.sockets.length, t.net.syncs.length];
    s.deliver(hello(), errorFrame("attach-failed"));
    await probed(t, "present");
    expect([t.net.sockets.length, t.net.syncs.length]).toEqual(counts);
    t.clock.advance(999);
    await settle();
    expect([t.net.sockets.length, t.net.syncs.length]).toEqual(counts);
    t.clock.advance(1);
    expect([t.net.sockets.length, t.net.syncs.length]).toEqual([counts[0] + 1, counts[1]]);
  });
});

describe("a file a refused attach left unchecked", () => {
  /// What the pump says of the file: settled, saved and unchecked.
  function state(t: Rig): { settled: boolean; saved: boolean; unchecked: boolean } {
    const reading = t.pump.reading();
    return { settled: t.pump.settledNow(), saved: reading.status === "saved", unchecked: reading.unchecked };
  }
  const HELD = { settled: false, saved: false, unchecked: true };
  const CLEAR = { settled: true, saved: true, unchecked: false };

  /// A started pump with nothing queued whose socket's attach the server refused.
  function refusedClean(): Rig {
    const t = rig();
    t.pump.start();
    refuse(t);
    return t;
  }

  const SETTLES_NOTHING: [string, (t: Rig) => Promise<void>][] = [
    ["answers unknown", (t) => probed(t, "unknown")],
    ["fails", (t) => probed(t, new Error("network down"))],
    ["runs past its deadline", async (t) => {
      t.clock.advance(PROBE_TIMEOUT_MS);
      await settle();
    }],
  ];
  for (const [name, ending] of SETTLES_NOTHING) {
    it(`stays unchecked through the attach's backoff when its check ${name}, until an attach is answered`, async () => {
      const t = refusedClean();
      await ending(t);
      expect(state(t)).toEqual(HELD);
      t.clock.advance(999);
      expect([t.net.sockets.length, state(t)]).toEqual([1, HELD]);
      t.clock.advance(1);
      expect([t.net.sockets.length, state(t)]).toEqual([2, HELD]);
      answer(t);
      expect(state(t)).toEqual(CLEAR);
    });
  }

  it("stays unchecked when the attach after an unknown check is refused again, and through a check that finds the file there, until an attach is answered", async () => {
    const t = refusedClean();
    await probed(t, "unknown");
    expect(state(t)).toEqual(HELD);
    t.clock.advance(1000);
    refuse(t);
    expect(state(t)).toEqual(HELD);
    await probed(t, "present");
    // A file there settles nothing until an attach is answered.
    expect(state(t)).toEqual(HELD);
    attachesAgainIn(t, 2000);
    answer(t);
    expect(state(t)).toEqual(CLEAR);
  });

  it("tells its readers nothing when a check finds the file there, and tells them when the next attach settles it", async () => {
    const t = refusedOverSocket();
    const before = t.pump.reading();
    const changes = t.host.changes;
    await probed(t, "present");
    // A file there settles nothing, so the readers hear nothing; the attach answered next settles it, and they hear that.
    const present = { reading: t.pump.reading(), changes: t.host.changes - changes };
    t.clock.advance(1000);
    answer(t);
    const after = t.pump.reading();
    expect(present).toEqual({ reading: before, changes: 0 });
    expect([before.unchecked, before.checking, after.unchecked, after.checking, t.host.changes - changes > 0]).toEqual([true, true, false, false, true]);
  });

  const ENDINGS: [string, (t: Rig) => void][] = [
    ["a newer attempt", (t) => t.pump.wake({ gapMs: 4000, suspended: false })],
    ["a freeze and its thaw", (t) => {
      t.pump.freeze();
      expect(state(t)).toEqual(HELD);
      t.pump.thaw();
    }],
  ];
  for (const [name, end] of ENDINGS) {
    for (const answered of [false, true]) {
      it(`stays unchecked through ${name}, its check ${answered ? "answered unknown" : "still out"}, until the next attach is answered`, async () => {
        const t = refusedClean();
        if (answered) await probed(t, "unknown");
        end(t);
        expect([t.net.sockets.length, state(t)]).toEqual([2, HELD]);
        expect(t.host.probes[0].signal?.aborted).toBe(true);
        await probed(t, "present");
        expect(state(t)).toEqual(HELD);
        answer(t);
        expect(state(t)).toEqual(CLEAR);
      });
    }
  }
});
