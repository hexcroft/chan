// @vitest-environment jsdom
//
// A pumped tab's thaw from a Page Lifecycle freeze, through a simulated page's real tab, registry and sync modules over the fake lock manager. The freeze puts the page's names in doubt and the browser ends the tab's socket; the thaw dials only once the wake check has settled the doubt, and then at once, past the socket's backoff. An edit the server has not confirmed goes out once on the new socket after its attach is answered, and the wall-clock probe's first tick after the thaw, which spans the frozen spell, dials nothing more. A second freeze soon after a thaw thaws the same way, and so does a thaw whose return to visible comes before its resume.

import { afterEach, beforeEach, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, pumpedPage, pushesOf, typeText } from "../__tests__/pumpedPage";
import { closePages, settle, type Page } from "../__tests__/recoveryHarness";
import { hello, L1, resume } from "../__tests__/replicaPump";
import { WAKE_PROBE_MS } from "../wakeGap";
import { WS_RETRY_MIN_MS } from "./replica/pump";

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

/// A Page Lifecycle event, as the browser fires it at the page's one document. The page's registry listens on its own document and its pumps on the global one; the registry, which the app root installs before the first pump, hears it first.
function lifecycle(p: Page, type: "freeze" | "resume" | "visibilitychange"): void {
  p.doc.dispatchEvent(new Event(type));
  document.dispatchEvent(new Event(type));
}

// The freeze is 3 s, so the wall-clock probe's sample gap stays at most 5 s, within its 6 s threshold, through the advance at the end: the probe cannot wake the pump on its own.
test.each(["before", "after"] as const)("a thaw over an unconfirmed edit, with the browser's close of the old socket delivered %s it, dials once the wake check settles the page's names, at once, and sends the edit once on the new socket after its attach is answered", async (closeAt) => {
  const p = await pumpedPage(manager, "a");
  const sync = p.sync!;
  sync.goLive();
  await settle(p);
  await typeText(p, `${DISK}one\n`);
  const id = copyIdOf(p);
  const names = { [id]: "F1" };
  const old = sync.lastDocSocket();
  const sent = pushesOf(p, names);

  lifecycle(p, "freeze");
  const armed = p.copies.doubtArmed();
  vi.setSystemTime(Date.now() + 3000);
  if (closeAt === "before") old.onclose?.({ code: 1001 });
  lifecycle(p, "resume");
  if (closeAt === "after") old.onclose?.({ code: 1001 });
  const inDoubt = { armed: p.copies.doubtArmed(), sockets: sync.docSockets.length, pushes: pushesOf(p, names) };

  // Microtasks only: the lock probes answer and the grant kicks the pump, and no timer runs.
  await settle(p);
  const fresh = sync.lastDocSocket();
  const settled = { armed: p.copies.doubtArmed(), sockets: sync.docSockets.length, oldClosed: old.closed, client: fresh.param("client") === id, pushes: fresh.pushes().length };
  fresh.deliver(hello());
  await settle(p);
  const atHello = fresh.pushes().length;
  fresh.deliver(resume(1, L1));
  await settle(p);
  await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS + 100);
  await settle(p);

  expect({ sent, armed, inDoubt, settled, atHello, after: { sockets: sync.docSockets.length, pushes: pushesOf(p, names), onFresh: fresh.pushes().length } }).toEqual({
    sent: [["F1:1"]],
    armed: true,
    inDoubt: { armed: true, sockets: 1, pushes: [["F1:1"]] },
    settled: { armed: false, sockets: 2, oldClosed: true, client: true, pushes: 0 },
    atHello: 0,
    after: { sockets: 2, pushes: [["F1:1"], ["F1:1"]], onFresh: 1 },
  });
});

// Each page loads its own modules, so its wake detector's 2 s probe starts with the page's first pump under this test's clock and ticks in the advance below. A frozen page's probe does not tick, so the first tick after the thaw spans the freeze.
test.each([5000, 8000])("after a thaw from a freeze of %i ms, the wall-clock probe's next tick neither dials again nor ends the socket the thaw dialed", async (ms) => {
  const p = await pumpedPage(manager, "a");
  const sync = p.sync!;
  sync.goLive();
  await settle(p);
  const old = sync.lastDocSocket();

  lifecycle(p, "freeze");
  vi.setSystemTime(Date.now() + ms);
  lifecycle(p, "resume");
  old.onclose?.({ code: 1001 });
  await settle(p);
  const atThaw = sync.docSockets.length;
  const thawed = sync.lastDocSocket();
  sync.goLive(thawed);
  await settle(p);
  await vi.advanceTimersByTimeAsync(WAKE_PROBE_MS + 100);
  await settle(p);

  expect({ atThaw, afterTick: sync.docSockets.length, thawedOpen: !thawed.closed }).toEqual({ atThaw: 2, afterTick: 2, thawedOpen: true });
});

// The first thaw's socket is live before the second freeze, so only the second thaw's own wake or the old socket's backoff can dial the third.
test.each([100, 300])("a second freeze %i ms after the first thaw dials again once the wake check settles the page's names, at once, with no wait for the old socket's backoff", async (ms) => {
  const p = await pumpedPage(manager, "a");
  const sync = p.sync!;
  sync.goLive();
  await settle(p);

  const thaws: Array<{ inDoubt: { armed: boolean; sockets: number }; settled: number }> = [];
  for (const spell of [5000, ms]) {
    const old = sync.lastDocSocket();
    lifecycle(p, "freeze");
    vi.setSystemTime(Date.now() + spell);
    lifecycle(p, "resume");
    const inDoubt = { armed: p.copies.doubtArmed(), sockets: sync.docSockets.length };
    old.onclose?.({ code: 1001 });
    await settle(p);
    thaws.push({ inDoubt, settled: sync.docSockets.length });
    if (sync.lastDocSocket() !== old) sync.goLive(sync.lastDocSocket());
    await settle(p);
  }
  await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS + 100);
  await settle(p);

  expect({ thaws, after: sync.docSockets.length }).toEqual({
    thaws: [
      { inDoubt: { armed: true, sockets: 1 }, settled: 2 },
      { inDoubt: { armed: true, sockets: 2 }, settled: 3 },
    ],
    after: 3,
  });
});

// The page was hidden 2 s before it thawed, under the socket's silence, so only the thaw itself can dial at the return to visible.
test("a hidden freeze of 2000 ms whose thaw fires visibilitychange before resume dials at the return to visible once the wake check settles the page's names, and the resume after it dials nothing more", async () => {
  const p = await pumpedPage(manager, "a");
  const sync = p.sync!;
  sync.goLive();
  await settle(p);
  const old = sync.lastDocSocket();
  let state: DocumentVisibilityState = "visible";
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
  const visibility = (to: DocumentVisibilityState): void => {
    state = to;
    p.doc.visibilityState = to;
    lifecycle(p, "visibilitychange");
  };

  try {
    visibility("hidden");
    lifecycle(p, "freeze");
    vi.setSystemTime(Date.now() + 2000);
    visibility("visible");
    const inDoubt = { armed: p.copies.doubtArmed(), sockets: sync.docSockets.length };
    await settle(p);
    const settled = { armed: p.copies.doubtArmed(), sockets: sync.docSockets.length, oldClosed: old.closed };
    lifecycle(p, "resume");
    old.onclose?.({ code: 1001 });
    await settle(p);
    const resumed = sync.docSockets.length;
    await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS + 100);
    await settle(p);

    expect({ inDoubt, settled, resumed, after: sync.docSockets.length }).toEqual({
      inDoubt: { armed: true, sockets: 1 },
      settled: { armed: false, sockets: 2, oldClosed: true },
      resumed: 2,
      after: 2,
    });
  } finally {
    Reflect.deleteProperty(document, "visibilityState");
  }
});
