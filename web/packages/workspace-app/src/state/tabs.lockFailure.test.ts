// @vitest-environment jsdom
//
// A pumped tab whose page's lock manager fails while the tab holds a run the server has not confirmed. The tab module itself takes the tab's way on, with nothing else listening: its text is kept as a copy of its own, unprotected, naming that run, and the tab reloads from the file under a fresh private allocator that numbers and attaches again. Where that copy cannot be kept, or a close holds the tab's writes, the tab is left as it was, its edits unsent and its escape offered.
//
// Each page is loaded through `openPage` with replica sync on: the real tab, registry, offers and pump over the one jsdom localStorage and one FakeLockManager.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, hubOf, pumpedPage, pushesOf, queueOf, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, focus, recoveryKeys, settle, stored, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";

let manager: FakeLockManager;
let watch: StorageWatch;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
  watch = watchStorage(manager);
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

const EDITED = `${DISK}one\n`;

/// A pumped tab in window "a" whose socket is live, with `EDITED` typed, pushed under its allocator and never answered.
async function queued(): Promise<{ p: Page; first: string; lifetime: string }> {
  const p = await pumpedPage(manager, "a");
  p.sync!.goLive(p.sync!.lastDocSocket());
  await settle(p);
  await typeText(p, EDITED);
  return { p, first: copyIdOf(p), lifetime: tabOf(p).tabLifetimeId };
}

/// The page's lock manager throws at its next request, which the wake check a focus runs makes.
async function failManager(p: Page): Promise<void> {
  p.faults.request = "throw";
  focus(p);
  await settle(p);
}

/// The stored text copies that hold `text`, as their key form and lineage, with `names` standing for ids a test cannot spell.
function textCopies(text: string, names: Record<string, string>): Array<{ lock: unknown; lineage: string[] }> {
  return recoveryKeys().map((k) => stored(k)).filter((v) => v?.kind === "text" && v.text === text).map((v) => ({
    lock: v!.lock,
    lineage: (v!.lineage as Array<{ id: string; upTo: number }>).map((e) => `${names[e.id] ?? e.id}:${e.upTo}`),
  }));
}

describe("a lock manager that fails while a pumped tab holds a run the server has not confirmed", () => {
  test("the tab keeps its text as a copy of its own and reloads under a fresh private allocator, which numbers and attaches again", async () => {
    const { p, first, lifetime } = await queued();
    const sockets = p.sync!.docSockets.length;

    await failManager(p);
    await settle(p);
    const second = copyIdOf(p);
    const names = { [first]: "F1", [second]: "F2" };
    const r = hubOf(p).replica();
    const reloaded = {
      text: hubOf(p).text(), fresh: second !== first, client: names[r.clientId], queue: queueOf(p, names),
      numbering: p.copies.numberingAllowed(lifetime), suspended: p.copies.copyStatus(lifetime).suspended,
      escape: textCopies(EDITED, names), dialed: p.sync!.docSockets.length > sockets,
    };
    await typeText(p, `${DISK}again\n`);
    const socket = p.sync!.lastDocSocket();
    p.sync!.goLive(socket);
    await settle(p);

    expect({ reloaded, attachedAs: names[socket.param("client") ?? ""], pushes: socket.pushes().map((push) => push.updates.map((u) => `${names[u.clientID]}:${u.seq}`)) }).toEqual({
      reloaded: {
        text: DISK, fresh: true, client: "F2", queue: [], numbering: true, suspended: false,
        escape: [{ lock: false, lineage: ["F1:1"] }], dialed: true,
      },
      attachedAs: "F2",
      pushes: [["F2:1"]],
    });
  });

  test("where no copy of its text can be kept, the tab keeps its text and its run, sends nothing, and still offers Keep my text as a copy", async () => {
    const { p, first, lifetime } = await queued();
    const pushes = pushesOf(p).length;
    watch.writeFault = (key) => (key.startsWith("chan:recovery:") ? new DOMException("full", "QuotaExceededError") : undefined);

    await failManager(p);
    await vi.advanceTimersByTimeAsync(5000);
    await settle(p);
    const r = hubOf(p).replica();

    expect({
      text: hubOf(p).text(), sameClient: r.clientId === first, queue: queueOf(p, { [first]: "F1" }), sent: pushesOf(p).length - pushes,
      numbering: p.copies.numberingAllowed(lifetime), status: p.copies.copyStatus(lifetime), escape: p.tabs.keepReplicaTextAsCopy(tabOf(p).id),
    }).toEqual({
      text: EDITED, sameClient: true, queue: ["F1:1"], sent: 0, numbering: false,
      status: expect.objectContaining({ suspended: true, failure: "quota" }),
      escape: "quota",
    });
  });

  test("while a close holds the tab's writes, nothing of the tab is kept or reloaded: it stays as it was, and once the close lets it go Keep my text as a copy takes the same way on", async () => {
    const { p, first, lifetime } = await queued();
    const barrier = await import("./closeBarrier.svelte");
    const reads = (): number => vi.mocked(p.client.api.readStream).mock.calls.length;
    const before = { reads: reads(), pushes: pushesOf(p).length };
    barrier.raiseCloseBarrier("closing", { kind: "targets", lifetimes: new Set([lifetime]), panes: new Set() });

    await failManager(p);
    await settle(p);
    const r = hubOf(p).replica();
    const held = {
      text: hubOf(p).text(), sameClient: r.clientId === first, queue: queueOf(p, { [first]: "F1" }), reads: reads() - before.reads, sent: pushesOf(p).length - before.pushes,
      suspended: p.copies.copyStatus(lifetime).suspended,
    };
    barrier.lowerCloseBarrier("closing");
    await settle(p);
    const escape = p.tabs.keepReplicaTextAsCopy(tabOf(p).id);
    await settle(p);
    const second = copyIdOf(p);

    expect({ held, escape, reads: reads() - before.reads, text: hubOf(p).text(), fresh: second !== first, client: hubOf(p).replica().clientId === second, escapes: textCopies(EDITED, { [first]: "F1" }) }).toEqual({
      held: { text: EDITED, sameClient: true, queue: ["F1:1"], reads: 0, sent: 0, suspended: true },
      escape: "kept",
      reads: 1,
      text: DISK,
      fresh: true,
      client: true,
      escapes: [{ lock: false, lineage: ["F1:1"] }],
    });
  });
});
