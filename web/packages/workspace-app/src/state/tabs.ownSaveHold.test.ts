// @vitest-environment jsdom
//
// A tab's close makes one save of its tab, and that save passes the close's
// own hold on the tab's classic writes. It does not pass another close's:
// while a report the host may still freeze also holds the tab, a write the
// tab's close still has to send waits, as any other write of the tab does.
//
// The state is reached through the page's own paths. A draft's tab is
// closed; its close's save is answered stale, which the drafts list decides,
// so the save's one retry is still to come. A host request arrives meanwhile:
// it ends the tab's close as Keep editing, drains and reports the edit at
// risk, and its report holds the tab beside the hold the tab's close has not
// let go of yet. Then the drafts list answers.
//
// A fake desktop answers each invoke; the real tabs, recovery copies and
// close controller run on one simulated page with fake timers, and the file
// API's write and drafts list are stood in for.

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";

import { deferred, fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { draftPath } from "../__tests__/drafts";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type ClientModule = typeof import("../api/client");
type ErrorsModule = typeof import("../api/errors");
type NotifyModule = typeof import("./notify.svelte");
type WriteAnswer = Awaited<ReturnType<ClientModule["api"]["write"]>>;

const PANE = "pane-test";
const DRAFT = draftPath("untitled-5");
const WRITTEN = { mtime: 200, mtime_ns: "200000000000" } as WriteAnswer;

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

interface Closing {
  p: Page;
  cp: Controller;
  docId: string;
  write: MockInstance;
  /// The tab's close, still running.
  closing: Promise<void>;
  /// Answer the drafts list with the draft still there.
  list(): void;
}

function tab(p: Page): FileTab {
  return p.harness.readTab("t1")!;
}

function held(p: Page): boolean {
  return p.tabs.classicWriteSuspended(tab(p).tabLifetimeId);
}

async function settled(p: Page): Promise<void> {
  await microtasks();
  await settle(p);
  await microtasks();
}

/// A page whose one tab is a draft's, holding typed text, with its close
/// begun: the close's one save was sent and answered stale, and waits on the
/// drafts list.
async function closingDraft(): Promise<Closing> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([
    p.harness.fileTab({ id: "t1", path: DRAFT, mode: "source", content: "# Draft\ntyped one\n", saved: "# Draft\n", savedMtimeNs: "100" }),
  ]);
  p.flush();
  host = fakeHost();
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const { api } = (await import("../api/client")) as ClientModule;
  const errors = (await import("../api/errors")) as ErrorsModule;
  ((await import("./notify.svelte")) as NotifyModule).setNotifyHandler(() => {});
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  const listed = deferred<Awaited<ReturnType<typeof api.listDrafts>>>();
  vi.spyOn(api, "listDrafts").mockImplementation(() => listed.promise);
  const write = vi.spyOn(api, "write")
    .mockRejectedValueOnce(new errors.ApiError(409, "draft `untitled-5` session closed", { code: "draft_stale", name: "untitled-5" }))
    .mockResolvedValue(WRITTEN);
  const closing = p.tabs.closeTab(PANE, "t1");
  await settled(p);
  expect({ writes: write.mock.calls.length, listing: vi.mocked(api.listDrafts).mock.calls.length > 0, held: held(p) }).toEqual({
    writes: 1,
    listing: true,
    held: true,
  });
  return {
    p,
    cp,
    docId: cp.closeDocumentId()!,
    write,
    closing,
    list: () => listed.resolve({ drafts: [{ draftId: "life-untitled-5", name: "untitled-5" }], warnings: [] } as never),
  };
}

describe("the retry of a tab's close's own save", () => {
  test("is sent while only that close holds the tab", async () => {
    const c = await closingDraft();
    c.list();
    await settled(c.p);

    expect(c.write.mock.calls.length).toBe(2);
  });

  test("is not sent while a report the host may still freeze holds the tab too", async () => {
    const c = await closingDraft();
    host.request({ requestId: "r-quit", documentId: c.docId, action: "quit", mode: "report_only", drainMs: 100, activeTransfer: "none" });
    // The host's drain waits on the tab's running save until its budget ends.
    await vi.advanceTimersByTimeAsync(100);
    await settled(c.p);
    const reports = host.reports().map((r) => [r.requestId, r.phase, r.unconfirmedCount]);
    const before = { writes: c.write.mock.calls.length, held: held(c.p) };
    c.list();
    await settled(c.p);

    expect({ reports, before, writes: c.write.mock.calls.length, held: held(c.p) }).toEqual({
      reports: [["r-quit", "done", 1]],
      before: { writes: 1, held: true },
      writes: 1,
      held: true,
    });
  });
});
