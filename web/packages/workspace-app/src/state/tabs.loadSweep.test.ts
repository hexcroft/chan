// @vitest-environment jsdom
//
// A pumped tab's load and the sweep of the recovery copies at its path, in a page with Web Locks. The load takes its turn as it starts, installs the hub and writes the tab's fields with the tab still loading, waits for the sweep, and only then stops loading and starts its pump: nothing dials while the sweep runs. A copy the sweep resumes replaces the loaded replica under the load's own allocator, and the tab first attaches under the id that minted the copy's queue. A load a newer one superseded during its sweep never starts its pump; the newer load starts the one the tab's hub is bound to, however it ends, but never before the sweep of the load that bound it has ended. A load that verifies a Save here takes its turn reserved to verify. With replica sync off a load takes no turn and sweeps nothing. The sweep itself is a stand-in that the test ends.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

/// Every slot taken and given back, with what `seen` read as it was given back, and every sweep begun, which waits until the test ends it.
const sweeps = vi.hoisted(() => ({
  begun: [] as Array<{ tabId: string; lifetime: string; version: number; path: string; opts?: { verify?: boolean } }>,
  ended: [] as Array<{ tabId: string; version: number; seen: unknown }>,
  seen: (): unknown => undefined,
  runs: [] as Array<{ sweep: SweepLike; end: (how?: string) => void }>,
}));

interface SweepLike {
  readonly slot: { readonly tabId: string; readonly version: number };
  readonly loaded: string;
  current(): boolean;
  resume(copy: unknown, envelope: { id: string; lineage: readonly { id: string; upTo: number }[] }): "resumed" | "busy";
}

vi.mock("./recoveryOffers.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./recoveryOffers.svelte")>();
  return {
    ...actual,
    beginLoadSlot: (tabId: string, lifetime: string, version: number, path: string, opts?: { verify?: boolean }) => {
      sweeps.begun.push({ tabId, lifetime, version, path, opts });
      return { tabId, lifetime, version, prefix: path };
    },
    endLoadSlot: (slot: { tabId: string; version: number }) => {
      sweeps.ended.push({ tabId: slot.tabId, version: slot.version, seen: sweeps.seen() });
    },
    sweepAtInstall: (sweep: SweepLike) => new Promise<string>((resolve) => {
      sweeps.runs.push({ sweep, end: (how = "none") => resolve(how) });
    }),
  };
});
vi.mock("./caretIndex");

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";
import "./docSyncReplica.svelte";
import { answer, blank, CAP, docSockets, goLive, installDocSockets, L1, lastDocSocket, PATH, proveGone, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "./notify.svelte";
import { copyFieldsOf, installRecoveryCopies } from "./recoveryCopies.svelte";
import { lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { applyLocalTransaction, loadReplica, queueOf, restoreFromRecovery, serializeForRecovery, unprovedRetirements } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import { hubFor, pumpBindingOf, pumpFor, replicaSynced, resetTabDocsForTests, resumeTabDoc, tabDocFor } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, reloadTabFromDisk, saveMissingReplicaHere, setTabContentByPerson } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "swept-tab";

let stop: () => void = () => {};

beforeEach(() => {
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  sweeps.begun.length = 0;
  sweeps.ended.length = 0;
  sweeps.runs.length = 0;
  sweeps.seen = () => undefined;
  setNotifyHandler(() => {});
  installDocSockets();
  stop = installRecoveryCopies();
});

afterEach(async () => {
  lowerCloseBarrier("op-test");
  for (const run of sweeps.runs) run.end();
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  await turns();
}

/// A Reload of the tab reading `content`, not awaited.
function reload(content: string): Promise<void> {
  vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, content));
  return reloadTabFromDisk(TAB);
}

/// A copy another page left of `base` with `typed` appended, numbered 1 under `id` and not confirmed.
function queuedCopy(base: string, typed: string, id: string): ReplicaCopy {
  const loaded = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: base,
    authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
  }, id);
  const edited = applyLocalTransaction(loaded, ChangeSet.of({ from: base.length, insert: typed }, base.length)).replica;
  return serializeForRecovery(edited);
}

describe("a pumped load sweeps the copies at its path before its pump dials", () => {
  test("the tab stays loading over the installed text, with no socket, until the sweep ends; then its pump dials", async () => {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();
    const t = readTab(TAB)!;
    const during = {
      sweeps: sweeps.runs.length,
      loaded: sweeps.runs[0]?.sweep.loaded,
      current: sweeps.runs[0]?.sweep.current(),
      loading: t.loading,
      content: t.content,
      saved: t.saved,
      sockets: docSockets.length,
    };

    sweeps.runs[0]?.end();
    await loading;
    await settle();

    expect({ during, after: { loading: readTab(TAB)!.loading, sockets: docSockets.length } }).toEqual({
      during: { sweeps: 1, loaded: "hello\n", current: true, loading: true, content: "hello\n", saved: "hello\n", sockets: 0 },
      after: { loading: false, sockets: 1 },
    });
  });

  test("its turn is taken as the load starts, before the read answers, and given back once the tab reads as loaded", async () => {
    resetLayout([blank(TAB)]);
    let answerRead: (r: ReturnType<typeof answer>) => void = () => {};
    vi.spyOn(api, "readStream").mockReturnValue(new Promise((resolve) => (answerRead = resolve)));
    const loading = reloadTabFromDisk(TAB);
    const atStart = sweeps.begun.map((s) => [s.tabId, s.path, s.lifetime === readTab(TAB)!.tabLifetimeId]);

    answerRead(answer(PATH, "hello\n"));
    await settle();
    const whileSweeping = sweeps.ended.length;
    sweeps.seen = () => readTab(TAB)!.loading;
    sweeps.runs[0]?.end();
    await loading;

    expect({
      atStart,
      whileSweeping,
      ended: sweeps.ended.map((e) => ({ tab: e.tabId, sameLoad: e.version === sweeps.begun[0]?.version, loading: e.seen })),
      bound: sweeps.begun[0]?.version === pumpBindingOf(readTab(TAB)!)?.version,
    }).toEqual({ atStart: [[TAB, PATH, true]], whileSweeping: 0, ended: [{ tab: TAB, sameLoad: true, loading: false }], bound: true });
  });

  test("a load superseded during its sweep never starts its pump; the newer load starts its own once its sweep ends", async () => {
    resetLayout([blank(TAB)]);
    const first = reload("one\n");
    await settle();
    const second = reload("two\n");
    await settle();
    const firstStands = sweeps.runs[0]?.sweep.current();

    sweeps.runs[0]?.end();
    await first;
    await settle();
    const afterFirst = { sockets: docSockets.length, loading: readTab(TAB)!.loading };
    sweeps.runs[1]?.end();
    await second;
    await settle();

    expect({ firstStands, afterFirst, sockets: docSockets.length, text: hubFor(TAB)?.text(), loading: readTab(TAB)!.loading }).toEqual({
      firstStands: false,
      afterFirst: { sockets: 0, loading: true },
      sockets: 1,
      text: "two\n",
      loading: false,
    });
  });

  test("a newer load that fails while a load it superseded still sweeps leaves that load's pump undialed until that sweep ends", async () => {
    resetLayout([blank(TAB)]);
    const first = reload("one\n");
    await settle();
    const bound = hubFor(TAB)!.replica().clientId;
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("connection reset"));
    await reloadTabFromDisk(TAB);
    await settle();
    const t = readTab(TAB)!;
    const afterFailure = { sockets: docSockets.length, loading: t.loading, content: t.content, error: t.error };

    sweeps.runs[0]?.end();
    await first;
    await settle();

    expect({ afterFailure, sockets: docSockets.length, attachedAs: docSockets.at(-1)?.param("client") === bound }).toEqual({
      afterFailure: { sockets: 0, loading: false, content: "one\n", error: null },
      sockets: 1,
      attachedAs: true,
    });
  });

  test("a newer load that fails once the sweep of the load it superseded has ended starts that load's pump at once", async () => {
    resetLayout([blank(TAB)]);
    let failRead = (): void => {};
    const first = reload("one\n");
    await settle();
    vi.spyOn(api, "readStream").mockReturnValue(new Promise((_, reject) => (failRead = () => reject(new Error("connection reset")))));
    const second = reloadTabFromDisk(TAB);
    await settle();
    sweeps.runs[0]?.end();
    await first;
    await settle();
    const afterSweep = docSockets.length;

    failRead();
    await second;
    await settle();

    expect({ afterSweep, sockets: docSockets.length, loading: readTab(TAB)!.loading }).toEqual({ afterSweep: 0, sockets: 1, loading: false });
  });

  test("a load that begins while an earlier load still sweeps, left to start its pump, keeps that pump undialed while it reads", async () => {
    resetLayout([blank(TAB)]);
    const first = reload("one\n");
    await settle();
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("connection reset"));
    await reloadTabFromDisk(TAB);
    await settle();
    let failRead = (): void => {};
    vi.spyOn(api, "readStream").mockReturnValue(new Promise((_, reject) => (failRead = () => reject(new Error("connection reset")))));
    const third = reloadTabFromDisk(TAB);
    await settle();

    sweeps.runs[0]?.end();
    await first;
    await settle();
    const whileReading = { sockets: docSockets.length, loading: readTab(TAB)!.loading };
    failRead();
    await third;
    await settle();

    expect({ whileReading, sockets: docSockets.length, loading: readTab(TAB)!.loading }).toEqual({
      whileReading: { sockets: 0, loading: true },
      sockets: 1,
      loading: false,
    });
  });

  test("a load that verifies a Save here takes its turn reserved to verify, and a Reload an ordinary one", async () => {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();
    sweeps.runs[0]?.end();
    await loading;
    await settle();
    goLive();
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await settle();
    await proveGone(TAB, () => lastDocSocket().deliver({ type: "removed" }), settle);
    await settle();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "read").mockResolvedValue(answer(PATH, "hello!\n"));
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n"));

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    sweeps.runs[1]?.end();
    const result = await saving;

    expect({ result, turns: sweeps.begun.map((s) => s.opts?.verify === true) }).toEqual({ result: { kind: "verified" }, turns: [false, true] });
  });

  // A guard: in a page opted out of live sync a load is what it always was.
  test("in a page opted out of live sync a load takes no turn, sweeps nothing and ends loading with its install", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(TAB)]);
    await reload("hello\n");

    expect({ begun: sweeps.begun.length, sweeps: sweeps.runs.length, loading: readTab(TAB)!.loading, sockets: docSockets.length, doc: tabDocFor(TAB) })
      .toEqual({ begun: 0, sweeps: 0, loading: false, sockets: 0, doc: "legacy" });
  });
});

describe("a copy the sweep resumes", () => {
  test("replaces the loaded replica under the load's own allocator, inherits the copy's queue, and the tab attaches first under the copy's id", async () => {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();
    const allocator = hubFor(TAB)!.replica().clientId;
    const loadedPump = pumpFor(TAB);
    const copy = queuedCopy("hello\n", "typed\n", "x");

    const answered = sweeps.runs[0]?.sweep.resume(copy, { id: "x", lineage: [{ id: "x", upTo: 1 }] });
    const during = { sockets: docSockets.length, content: readTab(TAB)!.content, loading: readTab(TAB)!.loading };
    sweeps.runs[0]?.end("resumed");
    await loading;
    await settle();
    const r = hubFor(TAB)!.replica();

    expect({
      answered,
      during,
      clientId: r.clientId === allocator,
      copyId: copyFieldsOf(readTab(TAB)!.tabLifetimeId).copyId === allocator,
      queue: queueOf(r).map((u) => [u.client, u.seq]),
      inherited: r.held.get("x")?.inherited,
      newPump: pumpFor(TAB) !== loadedPump,
      text: hubFor(TAB)!.text(),
      attachedAs: docSockets.at(-1)?.param("client"),
      sockets: docSockets.length,
    }).toEqual({
      answered: "resumed",
      during: { sockets: 0, content: "hello\ntyped\n", loading: true },
      clientId: true,
      copyId: true,
      queue: [["x", 1]],
      inherited: true,
      newPump: true,
      text: "hello\ntyped\n",
      attachedAs: "x",
      sockets: 1,
    });
  });

  test("into a hub whose view is busy answers busy and leaves the load, its replica and its pump as they were", async () => {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();
    const hub = hubFor(TAB)!;
    const replica = hub.replica();
    const loadedPump = pumpFor(TAB);
    const busy = vi.spyOn(hub, "busy").mockReturnValue(true);

    const answered = sweeps.runs[0]?.sweep.resume(queuedCopy("hello\n", "typed\n", "x"), { id: "x", lineage: [{ id: "x", upTo: 1 }] });
    busy.mockRestore();
    const kept = { replica: hub.replica() === replica, pump: pumpFor(TAB) === loadedPump, content: readTab(TAB)!.content };
    sweeps.runs[0]?.end("offered");
    await loading;
    await settle();

    expect({ answered, kept, pump: pumpFor(TAB) === loadedPump, attachedAs: docSockets.at(-1)?.param("client") === replica.clientId })
      .toEqual({ answered: "busy", kept: { replica: true, pump: true, content: "hello\n" }, pump: true, attachedAs: true });
  });

  test("counts every lineage entry past the copy's queue as numbers no queue carries, unproved", async () => {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();

    const answered = sweeps.runs[0]?.sweep.resume(queuedCopy("hello\n", "typed\n", "x"), { id: "x", lineage: [{ id: "x", upTo: 1 }, { id: "y", upTo: 2 }] });
    sweeps.runs[0]?.end("resumed");
    await loading;

    expect(answered).toBe("resumed");
    expect(unprovedRetirements(hubFor(TAB)!.replica())).toEqual([{ id: "y", upTo: 2 }]);
  });

  test("into a hub the person edited while the sweep ran answers busy, and the edit stays", async () => {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");

    const answered = sweeps.runs[0]?.sweep.resume(queuedCopy("hello\n", "typed\n", "x"), { id: "x", lineage: [{ id: "x", upTo: 1 }] });
    const text = hubFor(TAB)!.text();
    sweeps.runs[0]?.end("offered");
    await loading;

    expect({ answered, text, content: readTab(TAB)!.content }).toEqual({ answered: "busy", text: "hello!\n", content: "hello!\n" });
  });

  test("while a close holds the tab's writes answers busy, and the load no longer stands for the sweep", async () => {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();
    raiseCloseBarrier("op-test", { kind: "page" });

    const stands = sweeps.runs[0]?.sweep.current();
    const answered = sweeps.runs[0]?.sweep.resume(queuedCopy("hello\n", "typed\n", "x"), { id: "x", lineage: [{ id: "x", upTo: 1 }] });
    const text = hubFor(TAB)!.text();
    sweeps.runs[0]?.end("ended");
    await loading;

    expect({ stands, answered, text }).toEqual({ stands: false, answered: "busy", text: "hello\n" });
  });

  test("from a load a newer one superseded answers busy and installs nothing", async () => {
    resetLayout([blank(TAB)]);
    const first = reload("one\n");
    await settle();
    const second = reload("two\n");
    await settle();

    const answered = sweeps.runs[0]?.sweep.resume(queuedCopy("one\n", "typed\n", "x"), { id: "x", lineage: [{ id: "x", upTo: 1 }] });
    const text = hubFor(TAB)?.text();
    for (const run of sweeps.runs) run.end();
    await Promise.all([first, second]);

    expect({ answered, text }).toEqual({ answered: "busy", text: "two\n" });
  });
});

describe("a resume into a load whose sweep has ended", () => {
  /// The tab loaded with "hello\n", its sweep ended and its socket live.
  async function live(): Promise<void> {
    resetLayout([blank(TAB)]);
    const loading = reload("hello\n");
    await settle();
    sweeps.runs[0]?.end();
    await loading;
    await settle();
    goLive();
    await settle();
  }

  test("retires the started pump and starts the new one at once, which attaches under the copy's id", async () => {
    await live();
    const first = lastDocSocket();
    const t = readTab(TAB)!;
    const binding = pumpBindingOf(t)!;
    const replica = restoreFromRecovery(queuedCopy("hello\n", "typed\n", "x"), hubFor(TAB)!.replica().clientId, [{ id: "x", upTo: 1 }]);

    const answered = resumeTabDoc(t, replica, binding.version);
    await settle();

    expect({
      answered,
      firstClosed: first.closed,
      sockets: docSockets.length,
      attachedAs: docSockets.at(-1)?.param("client"),
      text: hubFor(TAB)!.text(),
      synced: replicaSynced(TAB),
      version: pumpBindingOf(readTab(TAB)!)?.version,
    }).toEqual({ answered: "resumed", firstClosed: true, sockets: 2, attachedAs: "x", text: "hello\ntyped\n", synced: "hello\n", version: binding.version });
  });

  test("for another load than the one the tab's pump serves answers busy and keeps that pump", async () => {
    await live();
    const t = readTab(TAB)!;
    const pump = pumpFor(TAB);
    const binding = pumpBindingOf(t)!;
    const replica = restoreFromRecovery(queuedCopy("hello\n", "typed\n", "x"), hubFor(TAB)!.replica().clientId, [{ id: "x", upTo: 1 }]);

    const answered = resumeTabDoc(t, replica, binding.version + 1);
    await settle();

    expect({ answered, pump: pumpFor(TAB) === pump, closed: docSockets.at(-1)?.closed, sockets: docSockets.length, text: hubFor(TAB)!.text() })
      .toEqual({ answered: "busy", pump: true, closed: false, sockets: 1, text: "hello\n" });
  });

  // Where the load's file is, still being decided by its pump: a follow of the moved file, and a check whether it is gone with its GET still out.
  test.each([
    {
      name: "follows its moved file",
      word: () => {
        lastDocSocket().deliver({ type: "moved", from: PATH, to: "notes/b.md", epoch: L1, intent_id: "4d".repeat(16), done: false });
      },
      reading: () => ({ following: pumpFor(TAB)?.following()?.target ?? null }),
      held: { following: PATH },
    },
    {
      name: "checks whether its file is gone",
      word: () => {
        vi.spyOn(api, "probeFile").mockImplementation(() => new Promise(() => {}));
        lastDocSocket().deliver({ type: "removed" });
      },
      reading: () => ({ checking: pumpFor(TAB)?.reading().checking ?? null }),
      held: { checking: true },
    },
  ])("while the tab's pump $name answers busy and keeps that pump, its text and what it is deciding", async ({ word, reading, held }) => {
    await live();
    const t = readTab(TAB)!;
    const pump = pumpFor(TAB);
    const binding = pumpBindingOf(t)!;
    word();
    await settle();
    const sockets = docSockets.length;
    const replica = restoreFromRecovery(queuedCopy("hello\n", "typed\n", "x"), hubFor(TAB)!.replica().clientId, [{ id: "x", upTo: 1 }]);

    const answered = resumeTabDoc(readTab(TAB)!, replica, binding.version);
    await settle();

    expect({ answered, pump: pumpFor(TAB) === pump, sockets: docSockets.length - sockets, text: hubFor(TAB)!.text(), ...reading() })
      .toEqual({ answered: "busy", pump: true, sockets: 0, text: "hello\n", ...held });
  });
});
