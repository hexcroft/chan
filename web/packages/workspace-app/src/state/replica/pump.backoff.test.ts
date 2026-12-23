// The pump's socket retry: a socket that drops is dialed again after a wait that doubles from WS_RETRY_MIN_MS at each drop in a row and stops growing at WS_RETRY_MAX_MS, and an attach the server answers starts the wait at the minimum again.

import { describe, expect, it } from "vitest";
import { answer, rig, settle, type Rig } from "../../__tests__/replicaPump";
import { WS_RETRY_MAX_MS, WS_RETRY_MIN_MS } from "./pump";

/// Drops the newest socket `times` in a row, the sync route refusing the connection each time the pump tries it instead; how long the pump waited before each next dial, to the 100 ms.
async function redialDelays(t: Rig, times: number): Promise<number[]> {
  const delays: number[] = [];
  for (let i = 0; i < times; i += 1) {
    const before = { sockets: t.net.sockets.length, syncs: t.net.syncs.length };
    t.net.socket.drop();
    for (const call of t.net.syncs.slice(before.syncs)) call.reject(new Error("connection refused"));
    await settle();
    let waited = 0;
    while (t.net.sockets.length === before.sockets && waited < WS_RETRY_MAX_MS * 2) {
      t.clock.advance(100);
      waited += 100;
    }
    delays.push(waited);
  }
  return delays;
}

describe("the pump's socket retry", () => {
  it("doubles from the minimum at each drop in a row and stops at the maximum", async () => {
    const t = rig();
    t.pump.start();

    expect([WS_RETRY_MIN_MS, WS_RETRY_MAX_MS]).toEqual([1000, 16000]);
    expect(await redialDelays(t, 7)).toEqual([1000, 2000, 4000, 8000, 16000, 16000, 16000]);
  });

  it("starts at the minimum again once the server answers an attach", async () => {
    const t = rig();
    t.pump.start();
    const grown = await redialDelays(t, 3);
    answer(t);

    expect({ grown, after: await redialDelays(t, 2) }).toEqual({ grown: [1000, 2000, 4000], after: [1000, 2000] });
  });
});
