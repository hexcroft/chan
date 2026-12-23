// A socket attach the server refuses because another operation holds the path: the hello, then `{"type":"error","reason":"path-busy","message":"path busy"}`, then a close with 1008. The refusal is transient: nothing stops, nothing marks the file missing or in doubt, no file probe starts, the pump lets the socket go and dials again only once its backoff has passed, and the dial after the path frees attaches and carries the edit held meanwhile. Again and again, each refusal is followed by one dial in backoff.

import { describe, expect, it } from "vitest";
import { WS_RETRY_MAX_MS, WS_RETRY_MIN_MS, type PumpReading } from "./pump";
import { answer, errorFrame, hello, land, rig, text, type, type Rig } from "../../__tests__/replicaPump";

const BUSY = errorFrame("path-busy", "path busy");

/// The current socket hears the hello and the path-busy error, then the server closes it with 1008.
function refusedBusy(t: Rig): void {
  const s = t.net.socket;
  s.deliver(hello(), BUSY);
  s.drop(1008);
}

/// What a refusal could have changed in the reading.
function held(r: PumpReading) {
  return { stop: r.stop, missing: r.missing, unchecked: r.unchecked, sizeBlocked: r.sizeBlocked, exchangeRefused: r.exchangeRefused };
}
const UNCHANGED = { stop: null, missing: false, unchecked: false, sizeBlocked: null, exchangeRefused: null };

/// How long the pump waits before its next socket, its clock moved a millisecond at a time.
function waitForDial(t: Rig): number {
  const dials = t.net.sockets.length;
  let waited = 0;
  while (t.net.sockets.length === dials && waited < 60_000) {
    t.clock.advance(1);
    waited += 1;
  }
  return waited;
}

describe("a socket attach refused because the path is busy", () => {
  it("on the first attach: changes nothing of the file, starts no file probe, dials again after its backoff and attaches", () => {
    const t = rig();
    t.pump.start();
    const refusedOn = t.net.socket;
    refusedBusy(t);
    const refused = { held: held(t.pump.reading()), letGo: refusedOn.closed, dials: t.net.sockets.length };
    t.clock.advance(WS_RETRY_MIN_MS - 1);
    const early = t.net.sockets.length;
    t.clock.advance(1);
    answer(t);

    expect({ refused, early, dials: t.net.sockets.length, probes: t.host.probes.length, held: held(t.pump.reading()), status: t.pump.reading().status })
      .toEqual({ refused: { held: UNCHANGED, letGo: true, dials: 1 }, early: 1, dials: 2, probes: 0, held: UNCHANGED, status: "saved" });
  });

  it("with an edit held: the dial after the refusal attaches, sends the edit and lands it", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    refusedBusy(t);
    const waited = waitForDial(t);
    const s = answer(t);
    const pushed = s.pushes().length;
    land(s);

    expect({ waited, pushed, probes: t.host.probes.length, text: text(t), status: t.pump.reading().status })
      .toEqual({ waited: WS_RETRY_MIN_MS, pushed: 1, probes: 0, text: "ab", status: "saved" });
  });

  it("again and again: each refusal is followed by one dial in backoff, never at once, no file probe starts, and the dial after the path frees attaches", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const waits: number[] = [];
    const readings: ReturnType<typeof held>[] = [];
    for (let refusal = 0; refusal < 6; refusal += 1) {
      refusedBusy(t);
      readings.push(held(t.pump.reading()));
      waits.push(waitForDial(t));
    }
    const s = answer(t);
    land(s);

    expect({
      timed: waits.every((w) => w >= WS_RETRY_MIN_MS && w <= WS_RETRY_MAX_MS),
      readings: readings.every((r) => JSON.stringify(r) === JSON.stringify(UNCHANGED)),
      dials: t.net.sockets.length,
      probes: t.host.probes.length,
      text: text(t),
      status: t.pump.reading().status,
    }).toEqual({ timed: true, readings: true, dials: 7, probes: 0, text: "ab", status: "saved" });
  });
});
