// @vitest-environment jsdom
//
// The drain's second capture when there is nothing to wait on: it runs in
// the same turn as the first capture and the sends, before the call that
// started the close returns, so no other step of the page runs between what
// the drain sent and what it then reads and stores.
//
// A fake desktop answers each invoke; an editor's hold and send are stood in
// for by a registered flush that records each call.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";

type Controller = typeof import("./closePreflight.svelte");

let manager: FakeLockManager;
let host: FakeHost;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
});

afterEach(async () => {
  const cp = (await import("./closePreflight.svelte")) as Controller;
  cp.resetClosePreflightForTests();
  host?.remove();
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Booted {
  p: Page;
  cp: Controller;
  docId: string;
  /// Each hold and send of the tab's editor, then `return` once the call
  /// that started the close came back.
  log: string[];
}

/// A page with one unsaved classic tab, no session and no save running, so
/// a drain has nothing to wait on.
async function boot(): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: "notes/a.md", content: "unsaved one", saved: "saved\n" })]);
  p.flush();
  host = fakeHost();
  host.answer("prepare_window_close", () => null);
  const cp = (await import("./closePreflight.svelte")) as Controller;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  const log: string[] = [];
  p.tabs.registerPendingEditFlush("t1", { send: () => log.push("send"), hold: () => (log.push("hold"), false) });
  return { p, cp, docId: cp.closeDocumentId()!, log };
}

describe("a drain with nothing to wait on", () => {
  test.each([
    [
      "a host request",
      (b: Booted) => host.request({ requestId: "r1", documentId: b.docId, action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" }),
    ],
    ["the window's own close", (b: Booted) => void b.cp.beginWindowClose({ source: "red-dot" })],
    [
      "a tab's close",
      (b: Booted) => void b.cp.drainLocalClose(b.cp.beginLocalClose([b.p.harness.readTab("t1")!.tabLifetimeId], ["pane-test"])!),
    ],
  ])("captures, sends and captures again before the call that started %s returns", async (_name, start) => {
    const b = await boot();
    const timers = vi.getTimerCount();
    start(b);
    b.log.push("return");
    const armed = vi.getTimerCount() - timers;
    await microtasks();
    await settle(b.p);

    expect({ log: b.log.slice(0, 4), armed }).toEqual({ log: ["hold", "send", "hold", "return"], armed: 0 });
  });
});
