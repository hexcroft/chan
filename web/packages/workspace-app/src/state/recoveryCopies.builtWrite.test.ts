// @vitest-environment jsdom
//
// A whole text the person chooses for a pumped tab (a recovery copy's Restore) at the allocator's last number, in a page with Web Locks. The write needs a fresh allocator, whose lock the page only asks for then: until it is granted the write is refused with nothing changed, so its caller keeps what it offered, and whatever is typed meanwhile is held and numbered as soon as the grant arrives.
//
// The page is loaded through `openPage` with replica sync on: the real tab, registry and pump over one FakeLockManager.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, hubOf, pumpedPage, tabOf } from "../__tests__/pumpedPage";
import { closePages, settle, type Page } from "../__tests__/recoveryHarness";
import { L1 } from "../__tests__/replicaPump";
import { MAX_SEQ } from "./replica/replica";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// A pumped tab in window "a" whose socket is live and whose allocator has given out its last number, every one landed.
async function atLastNumber(): Promise<{ p: Page; first: string }> {
  const p = await pumpedPage(manager, "a");
  p.sync!.goLive(p.sync!.lastDocSocket());
  await settle(p);
  const hub = hubOf(p);
  const r = hub.replica();
  const held = new Map(r.held);
  held.set(r.clientId, { minted: MAX_SEQ - 1, sentUpTo: MAX_SEQ - 1, landedUpTo: MAX_SEQ - 1, landedEpoch: L1, inherited: false });
  hub.applyStep({ replica: { ...r, nextSeq: MAX_SEQ, held }, viewChange: null, outcome: "seeded" });
  await settle(p);
  return { p, first: copyIdOf(p) };
}

function queue(p: Page, names: Record<string, string>): Array<[string, number, boolean]> {
  return p.replica.queueOf(hubOf(p).replica()).map((u) => [names[u.client] ?? u.client, u.seq, u.built]);
}

describe("a whole text kept at the last number while the fresh allocator's lock is asked for", () => {
  test("is refused with nothing changed, and kept again once the page holds that lock it is one built update under it", async () => {
    const { p, first } = await atLastNumber();
    const before = hubOf(p).replica();
    const result = p.tabs.keepTabText(tabOf(p), "restored\n");
    const second = copyIdOf(p);
    const names = { [first]: "F1", [second]: "F2" };
    const refused = {
      result, same: hubOf(p).replica() === before, text: hubOf(p).text(), heldInput: hubOf(p).replica().heldInput !== null,
      moved: second !== first, owns: p.copies.ownsName(tabOf(p).tabLifetimeId, second),
    };
    await settle(p);
    const again = p.tabs.keepTabText(tabOf(p), "restored\n");
    await settle(p);

    expect({ refused, again, text: hubOf(p).text(), client: names[hubOf(p).replica().clientId], queue: queue(p, names), owns: p.copies.ownsName(tabOf(p).tabLifetimeId, second) }).toEqual({
      refused: { result: "refused", same: true, text: DISK, heldInput: false, moved: true, owns: false },
      again: "applied",
      text: "restored\n",
      client: "F2",
      queue: [["F2", 1, true]],
      owns: true,
    });
  });

  test("holds what is typed after the refusal and numbers it under the fresh allocator once its lock is granted, with nothing more typed", async () => {
    const { p, first } = await atLastNumber();
    expect(p.tabs.keepTabText(tabOf(p), "restored\n")).toBe("refused");
    const second = copyIdOf(p);
    const names = { [first]: "F1", [second]: "F2" };
    p.tabs.setTabContentByPerson(tabOf(p), `${DISK}typed\n`);
    const pending = { heldInput: hubOf(p).replica().heldInput !== null, queue: queue(p, names) };
    await settle(p);

    expect({ pending, heldInput: hubOf(p).replica().heldInput !== null, client: names[hubOf(p).replica().clientId], queue: queue(p, names), text: hubOf(p).text() }).toEqual({
      pending: { heldInput: true, queue: [] },
      heldInput: false,
      client: "F2",
      queue: [["F2", 1, false]],
      text: `${DISK}typed\n`,
    });
  });
});
