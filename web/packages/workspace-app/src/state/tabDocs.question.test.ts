// @vitest-environment jsdom
//
// The question a pumped tab asks, as the browser checks read it from the hub list the page exposes: none while no question is open, its reason and whether some edits may have landed once one is, the same question the tab's editor shows, none for a later life of the tab's id, and none again once the person answers. Through the real tab, registry and sync modules in a page with Web Locks.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { Text } from "@codemirror/state";
import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { hello, snapshot } from "../__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSockets, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { installRecoveryCopies } from "./recoveryCopies.svelte";
import type { AskWhy } from "./replica/replica";
import { hubFor, resetTabDocsForTests } from "./tabDocs.svelte";
import { answerReplicaQuestion, clearRecentlyClosedTabsForTest, setTabContentByPerson, shownReplicaQuestion } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

type Asked = { why: AskWhy; unknownOutcome: boolean } | null;

let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecoveryCopies();
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

async function edit(text: string): Promise<void> {
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
}

/// The tab loaded with "hello\n", live at the version its load read, and edited to "hello!\n".
async function editedLive(): Promise<void> {
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  await edit("hello!\n");
}

/// The tab's edit is pushed and its answer lost; the server then holds other text at version 2 and cannot say what landed, so the tab asks.
async function askedOverTheWire(): Promise<void> {
  await editedLive();
  expect(lastDocSocket().pushes()).toHaveLength(1);
  const before = docSockets.length;
  lastDocSocket().onclose?.({ code: 1006 });
  await settle();
  for (let spent = 0; docSockets.length === before && spent < 30_000; spent += 50) await vi.advanceTimersByTimeAsync(50);
  lastDocSocket().deliver(hello(), snapshot("other\n", 2, "gap", "unknown"));
  await settle();
}

/// What the page's hub list says of the tab's question, beside the question its editor shows.
function read(): { listed: Asked | undefined; shown: Asked } {
  const host = globalThis as { __chanReplicaProbe?: { hubs(): Array<{ tabId: string; question?: Asked }> } };
  const hub = host.__chanReplicaProbe?.hubs().find((h) => h.tabId === TAB);
  const q = shownReplicaQuestion(TAB)?.question ?? null;
  return { listed: hub?.question, shown: q === null ? null : { why: q.why, unknownOutcome: q.unknownOutcome } };
}

describe("the question a pumped tab asks, in the page's hub list", () => {
  test("is null while the tab asks none", async () => {
    await editedLive();

    expect(read()).toEqual({ listed: null, shown: null });
  });

  test("is the question the tab shows once one is asked over the wire, with some edits possibly landed", async () => {
    await askedOverTheWire();

    const asked = { why: "unknown-outcome", unknownOutcome: true };
    expect(read()).toEqual({ listed: asked, shown: asked });
  });

  test.each(["no-base", "conflict"] as const)("names the reason %s, with no edit in doubt, as the tab shows it", async (why) => {
    await editedLive();
    const r = hubFor(TAB)!.replica();
    const theirs = { epoch: r.base!.epoch, version: 2, text: Text.of(["other", ""]) };
    hubFor(TAB)!.applyStep({ replica: { ...r, question: { why, base: r.synced, theirs, unknownOutcome: false } }, viewChange: null, outcome: "asked" });
    await settle();

    const asked = { why, unknownOutcome: false };
    expect(read()).toEqual({ listed: asked, shown: asked });
  });

  test("is null for a later life of the tab's id, whose editor shows no question, while the pump of the earlier life still asks one", async () => {
    await askedOverTheWire();
    const earlier = readTab(TAB)!.tabLifetimeId;
    resetLayout([blank(TAB)]);
    const host = globalThis as { __chanReplicaProbe?: { hubs(): Array<{ tabId: string; pump?: unknown }> } };

    expect({ later: readTab(TAB)!.tabLifetimeId !== earlier, pumped: host.__chanReplicaProbe?.hubs().find((h) => h.tabId === TAB)?.pump !== undefined, asking: hubFor(TAB)?.replica().question?.why, read: read() })
      .toEqual({ later: true, pumped: true, asking: "unknown-outcome", read: { listed: null, shown: null } });
  });

  test.each(["mine", "theirs"] as const)("is null again once the person answers %s", async (choice) => {
    await askedOverTheWire();
    const shown = shownReplicaQuestion(TAB)!;
    const asked = read();

    const answer = answerReplicaQuestion(choice, shown);
    await settle();

    expect({ asked: asked.listed, answer: answer.kind, after: read() }).toEqual({
      asked: { why: "unknown-outcome", unknownOutcome: true },
      answer: "answered",
      after: { listed: null, shown: null },
    });
  });
});
