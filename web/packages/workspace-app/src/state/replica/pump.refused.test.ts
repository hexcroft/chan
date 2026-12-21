import { describe, expect, it } from "vitest";
import {
  errorFrame,
  flushFrame,
  hello,
  reply,
  rig,
  settle,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";

/// A started pump with one edit queued whose current socket answers its
/// attach with `attach-failed`.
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

  it("enters missing only on a current 404: stored at once, nothing dialed again", async () => {
    const t = refusedOverSocket();
    await probed(t, "absent");
    expect(t.pump.reading()).toMatchObject({ missing: true, status: "offline" });
    expect(t.host.stores).toBe(1);
    expect(text(t)).toBe("ab");
    type(t, "c");
    t.clock.advance(120_000);
    t.pump.wake({ gapMs: 120_000, suspended: true });
    expect(t.net.sockets).toHaveLength(1);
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
    await probed(t, "absent");
    expect(t.pump.reading().missing).toBe(true);
  });

  it("takes nothing from a probe a newer attempt overtook", async () => {
    const t = refusedOverSocket();
    t.pump.wake({ gapMs: 4000, suspended: false });
    expect(t.net.sockets).toHaveLength(2);
    await probed(t, "absent");
    expect(t.pump.reading().missing).toBe(false);
    expect(t.net.socket.closed).toBe(false);
    expect(t.host.stores).toBe(0);
  });

  it("tells a Save waiting on the refusal what the probe found", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const saved = t.pump.save();
    reply(t.net.sync, [hello(), errorFrame("attach-failed")]);
    await settle();
    expect(t.pump.reading().status).not.toBe("saved");
    await probed(t, "absent");
    expect(await saved).toBe("missing");

    const u = rig();
    u.pump.start();
    const unsure = u.pump.save();
    reply(u.net.sync, [hello(), errorFrame("attach-failed"), flushFrame(false)]);
    await settle();
    await probed(u, "present");
    expect(await unsure).toBe("unknown");
  });

  it("enters missing on a removed frame without a probe", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), { type: "removed" });
    expect(t.host.probes).toHaveLength(0);
    expect(t.pump.reading().missing).toBe(true);
    expect(t.host.stores).toBe(1);
    expect(t.net.socket.closed).toBe(true);
  });
});
